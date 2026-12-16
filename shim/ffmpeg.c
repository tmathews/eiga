// A small face on FFmpeg for the player: open a file, take pictures and
// sound from it in order, seek. Written in C against FFmpeg's own headers
// because its structs change layout between versions, which a binding
// copied into Rust would silently get wrong.

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/channel_layout.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/mastering_display_metadata.h>
#include <libavutil/opt.h>
#include <libavutil/pixdesc.h>
#include <libswresample/swresample.h>
#include <libswscale/swscale.h>
#include <limits.h>
#include <math.h>
#include <stdio.h>
#include <string.h>

typedef struct {
    int width, height; // the picture's size as shown, with square pixels
    double duration;   // seconds; 0 when the file doesn't say
    int sound_rate;    // every sound track comes out at this rate; 0 without sound
    char video[32];    // codec names, for the log
    char sound[32];
} EigaInfo;

// What a picture's values mean, as the file says.
enum { EIGA_MATRIX_UNKNOWN, EIGA_MATRIX_601, EIGA_MATRIX_709, EIGA_MATRIX_2020 };
enum { EIGA_TRANSFER_STANDARD, EIGA_TRANSFER_PQ, EIGA_TRANSFER_HLG };

typedef struct {
    double time;       // seconds from the start of the file
    // A picture: its planes' sizes in samples, bytes a sample (1, or 2 with
    // the value in the top bits unless `low`), and its colours. Fetched with
    // eiga_picture.
    int width, height, chroma_w, chroma_h, bytes, low;
    int matrix, full_range, transfer, wide, depth;
    double peak;       // nits; 0 when the file doesn't say
    int hardware;      // decoded by the GPU
    const float *samples; // stereo, interleaved; valid until the next call
    int frames;
    // A subtitle: shown from `time` to `end`, or until the next when `end`
    // is negative. Text is as the decoder gives it, in ASS markup. A
    // picture is RGBA at x, y on a canvas of the given size. Neither means
    // the subtitle before is cleared.
    double end;
    const char *text;
    const uint8_t *rgba;
    int x, y, w, h, canvas_w, canvas_h;
} EigaItem;

#define EIGA_MAX_SUBTITLES 64

typedef struct Eiga {
    AVFormatContext *fmt;
    AVCodecContext *vdec, *adec, *sdec;
    int vstream, astream, sstream;
    int subtitles[EIGA_MAX_SUBTITLES]; // the file's subtitle streams
    int subtitle_count;
    int sounds[EIGA_MAX_SUBTITLES];    // its sound streams
    int sound_count, sound_default;
    int rate;          // the rate every sound track is brought to
    AVBufferRef *hw;   // the GPU decoding device, when there is one
    enum AVPixelFormat hw_format;
    AVFrame *hwframe;  // a GPU picture brought into memory
    AVFrame *picture;  // the picture eiga_next returned: vframe or hwframe
    enum AVPixelFormat out_format;
    int layout;        // how the picture's planes are laid out: EIGA_PLANAR...
    double peak;       // the brightest the file says it gets, in nits
    char *text;        // the last subtitle's text or picture
    uint8_t *rgba;
    AVPacket *pkt;
    AVFrame *vframe, *aframe, *out;
    SwsContext *sws;
    SwrContext *swr;
    // What the resampler was set up for: it is made again when these change.
    int swr_rate, swr_format;
    AVChannelLayout swr_layout;
    double start;      // the file's first timestamp, in seconds
    double from;       // after a seek: what ends before this is dropped
    double vnext, anext; // where the next picture and sound fall without a timestamp
    int draining, vdone, adone;
    float *sound;
    int sound_cap;
    char err[256];
} Eiga;

int eiga_sound_select(Eiga *eiga, int n);
static int describe_picture(Eiga *eiga, EigaItem *item);

static int fail(Eiga *eiga, const char *what, int code) {
    char why[128];
    av_strerror(code, why, sizeof why);
    snprintf(eiga->err, sizeof eiga->err, "%s: %s", what, why);
    return -1;
}

const char *eiga_error(Eiga *eiga) { return eiga->err; }

// Offered the formats a picture can be decoded to: the GPU's when it can
// take this stream, and otherwise the first the CPU decodes to.
static enum AVPixelFormat pick_format(AVCodecContext *dec, const enum AVPixelFormat *formats) {
    Eiga *eiga = dec->opaque;
    for (const enum AVPixelFormat *f = formats; *f != AV_PIX_FMT_NONE; f++)
        if (*f == eiga->hw_format)
            return *f;
    for (const enum AVPixelFormat *f = formats; *f != AV_PIX_FMT_NONE; f++)
        if (!(av_pix_fmt_desc_get(*f)->flags & AV_PIX_FMT_FLAG_HWACCEL))
            return *f;
    return AV_PIX_FMT_NONE;
}

// Open the first GPU decoding device in `kinds`, a comma-separated list of
// FFmpeg's names for them, that decodes this codec.
static void open_hardware(Eiga *eiga, const AVCodec *codec, const char *kinds) {
    char list[128];
    snprintf(list, sizeof list, "%s", kinds ? kinds : "");
    for (char *save, *kind = strtok_r(list, ",", &save); kind; kind = strtok_r(NULL, ",", &save)) {
        enum AVHWDeviceType type = av_hwdevice_find_type_by_name(kind);
        if (type == AV_HWDEVICE_TYPE_NONE)
            continue;
        for (int i = 0;; i++) {
            const AVCodecHWConfig *config = avcodec_get_hw_config(codec, i);
            if (!config)
                break;
            if (config->device_type != type || !(config->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX))
                continue;
            if (av_hwdevice_ctx_create(&eiga->hw, type, NULL, NULL, 0) < 0)
                break;
            eiga->hw_format = config->pix_fmt;
            return;
        }
    }
}

static int open_decoder(Eiga *eiga, int stream, AVCodecContext **out, const char *hardware) {
    AVStream *st = eiga->fmt->streams[stream];
    const AVCodec *codec = avcodec_find_decoder(st->codecpar->codec_id);
    if (!codec)
        return AVERROR_DECODER_NOT_FOUND;
    AVCodecContext *dec = avcodec_alloc_context3(codec);
    if (!dec)
        return AVERROR(ENOMEM);
    int r = avcodec_parameters_to_context(dec, st->codecpar);
    if (r >= 0) {
        dec->pkt_timebase = st->time_base;
        dec->thread_count = 0; // as many as the machine has
        if (hardware) {
            open_hardware(eiga, codec, hardware);
            if (eiga->hw) {
                dec->hw_device_ctx = av_buffer_ref(eiga->hw);
                dec->opaque = eiga;
                dec->get_format = pick_format;
            }
        }
        r = avcodec_open2(dec, codec, NULL);
    }
    if (r < 0) {
        avcodec_free_context(&dec);
        return r;
    }
    *out = dec;
    return 0;
}

void eiga_close(Eiga *eiga) {
    if (!eiga)
        return;
    avcodec_free_context(&eiga->vdec);
    avcodec_free_context(&eiga->adec);
    avcodec_free_context(&eiga->sdec);
    av_free(eiga->text);
    av_free(eiga->rgba);
    avformat_close_input(&eiga->fmt);
    av_packet_free(&eiga->pkt);
    av_frame_free(&eiga->vframe);
    av_frame_free(&eiga->aframe);
    av_frame_free(&eiga->out);
    av_frame_free(&eiga->hwframe);
    av_buffer_unref(&eiga->hw);
    sws_free_context(&eiga->sws);
    swr_free(&eiga->swr);
    av_channel_layout_uninit(&eiga->swr_layout);
    av_free(eiga->sound);
    av_free(eiga);
}

// A picture's size once its pixels are made square.
static void shown_size(Eiga *eiga, const AVFrame *frame, int *w, int *h) {
    AVRational sar = av_guess_sample_aspect_ratio(eiga->fmt, eiga->fmt->streams[eiga->vstream], (AVFrame *)frame);
    *w = frame->width;
    *h = frame->height;
    if (sar.num > 0 && sar.den > 0 && sar.num != sar.den)
        *w = (int)llrint((double)frame->width * sar.num / sar.den);
}

// Open `path`. On failure returns NULL with the reason in `err`.
// The brightest a stream says it gets, in nits, from its light level or
// else from the screen it was mastered on; 0 when it doesn't say.
static double side_peak(const AVPacketSideData *data, int count) {
    const AVPacketSideData *light = av_packet_side_data_get(data, count, AV_PKT_DATA_CONTENT_LIGHT_LEVEL);
    if (light && ((AVContentLightMetadata *)light->data)->MaxCLL)
        return ((AVContentLightMetadata *)light->data)->MaxCLL;
    const AVPacketSideData *mastering = av_packet_side_data_get(data, count, AV_PKT_DATA_MASTERING_DISPLAY_METADATA);
    if (mastering && ((AVMasteringDisplayMetadata *)mastering->data)->has_luminance)
        return av_q2d(((AVMasteringDisplayMetadata *)mastering->data)->max_luminance);
    return 0;
}

// Open `path`, decoding video on the first of the GPU devices in `hardware`
// that can (NULL for none). On failure returns NULL with the reason in `err`.
Eiga *eiga_open(const char *path, const char *hardware, EigaInfo *info, char *err, int err_len) {
    Eiga *eiga = av_mallocz(sizeof *eiga);
    if (!eiga)
        return NULL;
    av_log_set_level(AV_LOG_ERROR);
    eiga->vstream = eiga->astream = eiga->sstream = -1;
    eiga->hw_format = AV_PIX_FMT_NONE;
    const char *step = "opening";
    int r = avformat_open_input(&eiga->fmt, path, NULL, NULL);
    if (r >= 0) {
        step = "reading its streams";
        r = avformat_find_stream_info(eiga->fmt, NULL);
    }
    if (r >= 0) {
        step = "finding its video";
        r = eiga->vstream = av_find_best_stream(eiga->fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    }
    if (r >= 0) {
        step = "opening its video decoder";
        r = open_decoder(eiga, eiga->vstream, &eiga->vdec, hardware);
    }
    if (r < 0) {
        fail(eiga, step, r);
        snprintf(err, err_len, "%s", eiga->err);
        eiga_close(eiga);
        return NULL;
    }
    // Sound that can't be decoded is left out: the picture still plays.
    int best = av_find_best_stream(eiga->fmt, AVMEDIA_TYPE_AUDIO, -1, eiga->vstream, NULL, 0);
    eiga->sound_default = -1;
    for (unsigned i = 0; i < eiga->fmt->nb_streams; i++) {
        AVStream *st = eiga->fmt->streams[i];
        if ((int)i != eiga->vstream)
            st->discard = AVDISCARD_ALL;
        if (!avcodec_find_decoder(st->codecpar->codec_id))
            continue;
        if (st->codecpar->codec_type == AVMEDIA_TYPE_SUBTITLE && eiga->subtitle_count < EIGA_MAX_SUBTITLES)
            eiga->subtitles[eiga->subtitle_count++] = i;
        if (st->codecpar->codec_type == AVMEDIA_TYPE_AUDIO && eiga->sound_count < EIGA_MAX_SUBTITLES) {
            if ((int)i == best || (best < 0 && eiga->sound_default < 0))
                eiga->sound_default = eiga->sound_count;
            eiga->sounds[eiga->sound_count++] = i;
        }
    }
    // Every track is brought to the first's rate, so the stream it plays
    // into need not change with the track.
    while (eiga->sound_default >= 0) {
        if (eiga_sound_select(eiga, eiga->sound_default) == 0) {
            eiga->rate = eiga->adec->sample_rate;
            break;
        }
        // That one won't open: try the next, and give up after the last.
        eiga->sound_default = eiga->sound_default + 1 < eiga->sound_count ? eiga->sound_default + 1 : -1;
    }
    AVStream *vst = eiga->fmt->streams[eiga->vstream];
    eiga->peak = side_peak(vst->codecpar->coded_side_data, vst->codecpar->nb_coded_side_data);

    eiga->pkt = av_packet_alloc();
    eiga->vframe = av_frame_alloc();
    eiga->aframe = av_frame_alloc();
    eiga->out = av_frame_alloc();
    eiga->hwframe = av_frame_alloc();
    eiga->sws = sws_alloc_context();
    if (eiga->sws) {
        eiga->sws->flags = SWS_BILINEAR;
        eiga->sws->threads = 1; // threaded, it leaves rows out of semi-planar output
    }
    if (eiga->fmt->start_time != AV_NOPTS_VALUE)
        eiga->start = eiga->fmt->start_time / (double)AV_TIME_BASE;
    eiga->from = -1;

    memset(info, 0, sizeof *info);
    AVCodecParameters *par = eiga->fmt->streams[eiga->vstream]->codecpar;
    AVFrame size = {.width = par->width, .height = par->height};
    shown_size(eiga, &size, &info->width, &info->height);
    if (eiga->fmt->duration != AV_NOPTS_VALUE)
        info->duration = eiga->fmt->duration / (double)AV_TIME_BASE;
    snprintf(info->video, sizeof info->video, "%s", avcodec_get_name(par->codec_id));
    if (eiga->adec) {
        info->sound_rate = eiga->rate;
        snprintf(info->sound, sizeof info->sound, "%s", avcodec_get_name(eiga->adec->codec_id));
    }
    return eiga;
}

// The GPU device decoding video, by FFmpeg's name for it, or NULL.
const char *eiga_hardware(Eiga *eiga) {
    if (!eiga->hw)
        return NULL;
    return av_hwdevice_get_type_name(((AVHWDeviceContext *)eiga->hw->data)->type);
}

int eiga_sound_count(Eiga *eiga) { return eiga->sound_count; }

// The sound track played unless told otherwise, or -1.
int eiga_sound_default(Eiga *eiga) { return eiga->sound_default; }

int eiga_subtitle_count(Eiga *eiga) { return eiga->subtitle_count; }

// Describe a stream for a menu: its language and title, or else its place.
static void describe(Eiga *eiga, int stream, int n, char *name, int len) {
    AVStream *st = eiga->fmt->streams[stream];
    const AVDictionaryEntry *lang = av_dict_get(st->metadata, "language", NULL, 0);
    const AVDictionaryEntry *title = av_dict_get(st->metadata, "title", NULL, 0);
    if (lang && title)
        snprintf(name, len, "%s - %s", lang->value, title->value);
    else if (lang || title)
        snprintf(name, len, "%s", lang ? lang->value : title->value);
    else
        snprintf(name, len, "Track %d", n + 1);
}

void eiga_subtitle_name(Eiga *eiga, int n, char *name, int len) { describe(eiga, eiga->subtitles[n], n, name, len); }

void eiga_sound_name(Eiga *eiga, int n, char *name, int len) { describe(eiga, eiga->sounds[n], n, name, len); }

// Decode sound track `n` from here on.
int eiga_sound_select(Eiga *eiga, int n) {
    if (n < 0 || n >= eiga->sound_count)
        return 0;
    AVCodecContext *dec = NULL;
    int r = open_decoder(eiga, eiga->sounds[n], &dec, NULL);
    if (r < 0)
        return fail(eiga, "sound", r);
    if (eiga->astream >= 0)
        eiga->fmt->streams[eiga->astream]->discard = AVDISCARD_ALL;
    avcodec_free_context(&eiga->adec);
    swr_free(&eiga->swr);
    eiga->adec = dec;
    eiga->astream = eiga->sounds[n];
    eiga->fmt->streams[eiga->astream]->discard = AVDISCARD_DEFAULT;
    eiga->adone = 0;
    return 0;
}

// Decode subtitle track `n` from here on, or none when `n` is negative.
int eiga_subtitle_select(Eiga *eiga, int n) {
    if (eiga->sstream >= 0)
        eiga->fmt->streams[eiga->sstream]->discard = AVDISCARD_ALL;
    avcodec_free_context(&eiga->sdec);
    eiga->sstream = -1;
    if (n < 0 || n >= eiga->subtitle_count)
        return 0;
    int r = open_decoder(eiga, eiga->subtitles[n], &eiga->sdec, NULL);
    if (r < 0)
        return fail(eiga, "subtitles", r);
    eiga->sstream = eiga->subtitles[n];
    eiga->fmt->streams[eiga->sstream]->discard = AVDISCARD_DEFAULT;
    return 0;
}

static double seconds(Eiga *eiga, int stream, int64_t ts) {
    return ts * av_q2d(eiga->fmt->streams[stream]->time_base) - eiga->start;
}

// Turn the decoded sound into stereo floats; returns frames, or < 0.
static int resample(Eiga *eiga) {
    AVFrame *f = eiga->aframe;
    if (!eiga->swr || eiga->swr_rate != f->sample_rate || eiga->swr_format != f->format ||
        av_channel_layout_compare(&eiga->swr_layout, &f->ch_layout)) {
        swr_free(&eiga->swr);
        AVChannelLayout stereo = AV_CHANNEL_LAYOUT_STEREO;
        int r = swr_alloc_set_opts2(&eiga->swr, &stereo, AV_SAMPLE_FMT_FLT, eiga->rate, &f->ch_layout,
                                    f->format, f->sample_rate, 0, NULL);
        if (r >= 0)
            r = swr_init(eiga->swr);
        if (r < 0)
            return r;
        eiga->swr_rate = f->sample_rate;
        eiga->swr_format = f->format;
        av_channel_layout_uninit(&eiga->swr_layout);
        av_channel_layout_copy(&eiga->swr_layout, &f->ch_layout);
    }
    int room = swr_get_out_samples(eiga->swr, f->nb_samples);
    if (room > eiga->sound_cap) {
        av_free(eiga->sound);
        eiga->sound = av_malloc_array(room, 2 * sizeof(float));
        eiga->sound_cap = eiga->sound ? room : 0;
        if (!eiga->sound)
            return AVERROR(ENOMEM);
    }
    uint8_t *out = (uint8_t *)eiga->sound;
    return swr_convert(eiga->swr, &out, room, (const uint8_t **)f->extended_data, f->nb_samples);
}

// Decode the subtitle in the packet just read into `item`; 1 when it held
// one.
static int subtitle(Eiga *eiga, EigaItem *item) {
    AVSubtitle sub;
    int got = 0;
    if (avcodec_decode_subtitle2(eiga->sdec, &sub, &got, eiga->pkt) < 0 || !got)
        return 0;
    double at = eiga->pkt->pts != AV_NOPTS_VALUE ? seconds(eiga, eiga->sstream, eiga->pkt->pts) : eiga->vnext;
    item->time = at + sub.start_display_time / 1000.0;
    item->end = -1;
    if (sub.end_display_time && sub.end_display_time != UINT32_MAX)
        item->end = at + sub.end_display_time / 1000.0;
    else if (eiga->pkt->duration > 0)
        item->end = at + eiga->pkt->duration * av_q2d(eiga->fmt->streams[eiga->sstream]->time_base);
    item->text = NULL;
    item->rgba = NULL;

    // Text: each rectangle is a line or more.
    size_t len = 0;
    for (unsigned i = 0; i < sub.num_rects; i++) {
        const char *t = sub.rects[i]->type == SUBTITLE_ASS ? sub.rects[i]->ass : sub.rects[i]->text;
        if (t)
            len += strlen(t) + 1;
    }
    if (len) {
        av_free(eiga->text);
        eiga->text = av_mallocz(len + 1);
        for (unsigned i = 0; eiga->text && i < sub.num_rects; i++) {
            const char *t = sub.rects[i]->type == SUBTITLE_ASS ? sub.rects[i]->ass : sub.rects[i]->text;
            if (t) {
                strcat(eiga->text, t);
                strcat(eiga->text, "\n");
            }
        }
        item->text = eiga->text;
    }

    // Pictures: each rectangle is a palette image, laid here onto one box
    // around them all.
    int x0 = INT_MAX, y0 = INT_MAX, x1 = 0, y1 = 0;
    for (unsigned i = 0; i < sub.num_rects; i++) {
        AVSubtitleRect *r = sub.rects[i];
        if (r->type != SUBTITLE_BITMAP || r->w <= 0 || r->h <= 0)
            continue;
        x0 = FFMIN(x0, r->x);
        y0 = FFMIN(y0, r->y);
        x1 = FFMAX(x1, r->x + r->w);
        y1 = FFMAX(y1, r->y + r->h);
    }
    if (x1 > x0 && y1 > y0 && (int64_t)(x1 - x0) * (y1 - y0) < (1 << 26)) {
        int w = x1 - x0, h = y1 - y0;
        av_free(eiga->rgba);
        eiga->rgba = av_mallocz((size_t)w * h * 4);
        for (unsigned i = 0; eiga->rgba && i < sub.num_rects; i++) {
            AVSubtitleRect *r = sub.rects[i];
            if (r->type != SUBTITLE_BITMAP || r->w <= 0 || r->h <= 0)
                continue;
            const uint32_t *palette = (const uint32_t *)r->data[1];
            for (int y = 0; y < r->h; y++) {
                const uint8_t *row = r->data[0] + y * r->linesize[0];
                uint8_t *out = eiga->rgba + ((size_t)(r->y - y0 + y) * w + (r->x - x0)) * 4;
                for (int x = 0; x < r->w; x++, out += 4) {
                    uint32_t c = palette[row[x]]; // 0xAARRGGBB
                    out[0] = c >> 16;
                    out[1] = c >> 8;
                    out[2] = c;
                    out[3] = c >> 24;
                }
            }
        }
        if (eiga->rgba) {
            item->rgba = eiga->rgba;
            item->x = x0;
            item->y = y0;
            item->w = w;
            item->h = h;
            item->canvas_w = eiga->sdec->width > 0 ? eiga->sdec->width : eiga->vdec->width;
            item->canvas_h = eiga->sdec->height > 0 ? eiga->sdec->height : eiga->vdec->height;
        }
    }
    avsubtitle_free(&sub);
    return 1;
}

// The next picture, run of sound or subtitle, in the order the decoders
// finish them. Returns 1 for a picture, to be fetched with eiga_picture; 2
// for sound; 3 for a subtitle; 0 at the end of the file; < 0 on failure.
int eiga_next(Eiga *eiga, EigaItem *item) {
    for (;;) {
        if (!eiga->vdone) {
            int r = avcodec_receive_frame(eiga->vdec, eiga->vframe);
            if (r >= 0) {
                AVFrame *f = eiga->vframe;
                double time = f->best_effort_timestamp != AV_NOPTS_VALUE
                                  ? seconds(eiga, eiga->vstream, f->best_effort_timestamp)
                                  : eiga->vnext;
                AVRational rate = eiga->fmt->streams[eiga->vstream]->avg_frame_rate;
                double length = f->duration > 0 ? f->duration * av_q2d(eiga->fmt->streams[eiga->vstream]->time_base)
                                : rate.num > 0 ? av_q2d(av_inv_q(rate))
                                               : 0;
                eiga->vnext = time + length;
                // Before the time sought: decoded for the pictures after it.
                if (time < eiga->from && time + length <= eiga->from) {
                    av_frame_unref(f);
                    continue;
                }
                item->time = time;
                return describe_picture(eiga, item);
            }
            if (r == AVERROR_EOF)
                eiga->vdone = 1;
            else if (r != AVERROR(EAGAIN))
                return fail(eiga, "video", r);
        }
        if (eiga->adec && !eiga->adone) {
            int r = avcodec_receive_frame(eiga->adec, eiga->aframe);
            if (r >= 0) {
                AVFrame *f = eiga->aframe;
                double time = f->best_effort_timestamp != AV_NOPTS_VALUE
                                  ? seconds(eiga, eiga->astream, f->best_effort_timestamp)
                                  : eiga->anext;
                double length = f->sample_rate > 0 ? f->nb_samples / (double)f->sample_rate : 0;
                eiga->anext = time + length;
                int frames = time + length <= eiga->from ? 0 : resample(eiga);
                av_frame_unref(f);
                if (frames < 0)
                    return fail(eiga, "sound", frames);
                if (frames == 0)
                    continue;
                item->time = time;
                item->samples = eiga->sound;
                item->frames = frames;
                return 2;
            }
            if (r == AVERROR_EOF)
                eiga->adone = 1;
            else if (r != AVERROR(EAGAIN))
                return fail(eiga, "sound", r);
        }
        if (eiga->draining) {
            if (eiga->vdone && (!eiga->adec || eiga->adone))
                return 0;
            continue;
        }
        int r = av_read_frame(eiga->fmt, eiga->pkt);
        if (r < 0) {
            // The end, or a file cut short: play out what the decoders hold.
            eiga->draining = 1;
            avcodec_send_packet(eiga->vdec, NULL);
            if (eiga->adec)
                avcodec_send_packet(eiga->adec, NULL);
            continue;
        }
        // A damaged packet is skipped rather than ending the file.
        if (eiga->pkt->stream_index == eiga->vstream)
            avcodec_send_packet(eiga->vdec, eiga->pkt);
        else if (eiga->adec && eiga->pkt->stream_index == eiga->astream)
            avcodec_send_packet(eiga->adec, eiga->pkt);
        else if (eiga->sdec && eiga->pkt->stream_index == eiga->sstream && subtitle(eiga, item)) {
            av_packet_unref(eiga->pkt);
            return 3;
        }
        av_packet_unref(eiga->pkt);
    }
}

static void keep(void *opaque, uint8_t *data) {
    (void)opaque;
    (void)data;
}

// How a picture's planes are taken: Y, U and V in planes of their own are
// woven; U and V already side by side are copied; anything else goes
// through swscale.
enum { EIGA_PLANAR, EIGA_SEMI_PLANAR, EIGA_SWSCALE };

static int layout_of(const AVPixFmtDescriptor *d) {
    uint64_t odd = AV_PIX_FMT_FLAG_BE | AV_PIX_FMT_FLAG_PAL | AV_PIX_FMT_FLAG_HWACCEL | AV_PIX_FMT_FLAG_RGB |
                   AV_PIX_FMT_FLAG_BITSTREAM | AV_PIX_FMT_FLAG_FLOAT;
    if (d->nb_components != 3 || !(d->flags & AV_PIX_FMT_FLAG_PLANAR) || (d->flags & odd))
        return EIGA_SWSCALE;
    int bytes = d->comp[0].depth > 8 ? 2 : 1;
    if (d->comp[0].step != bytes || d->comp[0].plane != 0)
        return EIGA_SWSCALE;
    if (d->comp[1].plane == 1 && d->comp[2].plane == 2 && d->comp[0].shift == 0)
        return EIGA_PLANAR;
    // U before V, and the value at the top of its sample.
    if (d->comp[1].plane == 1 && d->comp[2].plane == 1 && d->comp[1].offset < d->comp[2].offset &&
        d->comp[0].shift + d->comp[0].depth == 8 * bytes)
        return EIGA_SEMI_PLANAR;
    return EIGA_SWSCALE;
}

// The semi-planar format a picture goes to the GPU in: brightness in one
// plane, the two colours side by side in another, at the colour's own size.
// Deeper than 8 bits goes in 16 with the value at the top.
static enum AVPixelFormat gpu_format(const AVPixFmtDescriptor *d) {
    int deep = d->comp[0].depth > 8;
    enum AVPixelFormat f;
    if (d->log2_chroma_w == 0 && d->log2_chroma_h == 0)
        f = deep ? AV_PIX_FMT_P410 : AV_PIX_FMT_NV24;
    else if (d->log2_chroma_w == 1 && d->log2_chroma_h == 0)
        f = deep ? AV_PIX_FMT_P210 : AV_PIX_FMT_NV16;
    else
        f = deep ? AV_PIX_FMT_P010 : AV_PIX_FMT_NV12;
    // Whatever swscale can't write goes as 4:2:0.
    if (!sws_test_format(f, 1))
        f = deep ? AV_PIX_FMT_P010 : AV_PIX_FMT_NV12;
    return f;
}

// Fill in the picture just decoded: bring it into memory if the GPU decoded
// it, and say what its planes will hold. Returns 1, or < 0 on failure.
static int describe_picture(Eiga *eiga, EigaItem *item) {
    AVFrame *f = eiga->vframe;
    item->hardware = f->format == eiga->hw_format;
    if (item->hardware) {
        av_frame_unref(eiga->hwframe);
        int r = av_hwframe_transfer_data(eiga->hwframe, f, 0);
        if (r >= 0)
            r = av_frame_copy_props(eiga->hwframe, f);
        av_frame_unref(f);
        if (r < 0)
            return fail(eiga, "bringing a picture from the GPU", r);
        f = eiga->hwframe;
    }
    eiga->picture = f;
    const AVPixFmtDescriptor *d = av_pix_fmt_desc_get(f->format);
    if (!d)
        return fail(eiga, "picture", AVERROR(EINVAL));
    eiga->layout = layout_of(d);
    eiga->out_format = eiga->layout == EIGA_SWSCALE ? gpu_format(d) : f->format;
    const AVPixFmtDescriptor *out = av_pix_fmt_desc_get(eiga->out_format);
    item->width = f->width;
    item->height = f->height;
    item->chroma_w = AV_CEIL_RSHIFT(f->width, out->log2_chroma_w);
    item->chroma_h = AV_CEIL_RSHIFT(f->height, out->log2_chroma_h);
    item->bytes = out->comp[0].depth > 8 ? 2 : 1;
    item->depth = out->comp[0].depth;
    item->low = eiga->layout == EIGA_PLANAR && item->bytes == 2;

    switch (f->colorspace) {
    case AVCOL_SPC_BT470BG:
    case AVCOL_SPC_SMPTE170M:
        item->matrix = EIGA_MATRIX_601;
        break;
    case AVCOL_SPC_BT709:
        item->matrix = EIGA_MATRIX_709;
        break;
    case AVCOL_SPC_BT2020_NCL:
    case AVCOL_SPC_BT2020_CL:
        item->matrix = EIGA_MATRIX_2020;
        break;
    default:
        item->matrix = EIGA_MATRIX_UNKNOWN;
    }
    item->full_range = f->color_range == AVCOL_RANGE_JPEG;
    item->transfer = f->color_trc == AVCOL_TRC_SMPTE2084      ? EIGA_TRANSFER_PQ
                     : f->color_trc == AVCOL_TRC_ARIB_STD_B67 ? EIGA_TRANSFER_HLG
                                                              : EIGA_TRANSFER_STANDARD;
    item->wide = f->color_primaries == AVCOL_PRI_BT2020;
    // A picture's own light level, when it carries one, holds from there on.
    const AVFrameSideData *light = av_frame_get_side_data(f, AV_FRAME_DATA_CONTENT_LIGHT_LEVEL);
    const AVFrameSideData *mastering = av_frame_get_side_data(f, AV_FRAME_DATA_MASTERING_DISPLAY_METADATA);
    if (light && ((AVContentLightMetadata *)light->data)->MaxCLL)
        eiga->peak = ((AVContentLightMetadata *)light->data)->MaxCLL;
    else if (mastering && ((AVMasteringDisplayMetadata *)mastering->data)->has_luminance)
        eiga->peak = av_q2d(((AVMasteringDisplayMetadata *)mastering->data)->max_luminance);
    item->peak = eiga->peak;
    return 1;
}

// Write the picture eiga_next just returned into `luma` and `chroma`, sized
// as it said, rows packed tight. Its values are left as they are: the GPU
// turns them into colour.
int eiga_picture(Eiga *eiga, uint8_t *luma, uint8_t *chroma) {
    AVFrame *src = eiga->picture, *out = eiga->out;
    const AVPixFmtDescriptor *d = av_pix_fmt_desc_get(eiga->out_format);
    int bytes = d->comp[0].depth > 8 ? 2 : 1;
    int cw = AV_CEIL_RSHIFT(src->width, d->log2_chroma_w);
    int ch = AV_CEIL_RSHIFT(src->height, d->log2_chroma_h);
    if (eiga->layout != EIGA_SWSCALE) {
        av_image_copy_plane(luma, src->width * bytes, src->data[0], src->linesize[0], src->width * bytes,
                            src->height);
        if (eiga->layout == EIGA_SEMI_PLANAR) {
            av_image_copy_plane(chroma, cw * 2 * bytes, src->data[1], src->linesize[1], cw * 2 * bytes, ch);
        } else if (bytes == 1) {
            for (int y = 0; y < ch; y++) {
                const uint8_t *u = src->data[1] + (size_t)y * src->linesize[1];
                const uint8_t *v = src->data[2] + (size_t)y * src->linesize[2];
                uint8_t *o = chroma + (size_t)y * cw * 2;
                for (int x = 0; x < cw; x++) {
                    o[2 * x] = u[x];
                    o[2 * x + 1] = v[x];
                }
            }
        } else {
            // The values stay at the bottom of each sample, as the GPU is
            // told they are.
            for (int y = 0; y < ch; y++) {
                const uint16_t *u = (const uint16_t *)(src->data[1] + (size_t)y * src->linesize[1]);
                const uint16_t *v = (const uint16_t *)(src->data[2] + (size_t)y * src->linesize[2]);
                uint16_t *o = (uint16_t *)(chroma + (size_t)y * cw * 4);
                for (int x = 0; x < cw; x++) {
                    o[2 * x] = u[x];
                    o[2 * x + 1] = v[x];
                }
            }
        }
        av_frame_unref(src);
        return 0;
    }
    av_frame_unref(out);
    out->format = eiga->out_format;
    out->width = src->width;
    out->height = src->height;
    // The same colours, so swscale only rearranges the samples.
    out->color_range = src->color_range;
    out->colorspace = src->colorspace;
    out->color_primaries = src->color_primaries;
    out->color_trc = src->color_trc;
    out->chroma_location = src->chroma_location;
    size_t luma_len = (size_t)src->width * src->height * bytes;
    size_t chroma_len = (size_t)cw * ch * 2 * bytes;
    out->buf[0] = av_buffer_create(luma, luma_len, keep, NULL, 0);
    out->buf[1] = av_buffer_create(chroma, chroma_len, keep, NULL, 0);
    if (!out->buf[0] || !out->buf[1]) {
        av_frame_unref(out);
        return fail(eiga, "picture", AVERROR(ENOMEM));
    }
    out->data[0] = luma;
    out->data[1] = chroma;
    out->linesize[0] = src->width * bytes;
    out->linesize[1] = cw * 2 * bytes;
    int r = sws_scale_frame(eiga->sws, out, src);
    av_frame_unref(out);
    av_frame_unref(src);
    return r < 0 ? fail(eiga, "picture", r) : 0;
}

// Carry on from `time`: the file moves to the keyframe before it, by its
// own index, and what the decoders then produce before `time` is dropped.
int eiga_seek(Eiga *eiga, double time) {
    int64_t ts = (int64_t)((time + eiga->start) * AV_TIME_BASE);
    int r = avformat_seek_file(eiga->fmt, -1, INT64_MIN, ts, ts, 0);
    if (r < 0)
        r = av_seek_frame(eiga->fmt, -1, ts, AVSEEK_FLAG_BACKWARD);
    if (r < 0)
        return fail(eiga, "seek", r);
    avcodec_flush_buffers(eiga->vdec);
    if (eiga->adec)
        avcodec_flush_buffers(eiga->adec);
    if (eiga->sdec)
        avcodec_flush_buffers(eiga->sdec);
    swr_free(&eiga->swr);
    av_frame_unref(eiga->vframe);
    av_frame_unref(eiga->hwframe);
    eiga->draining = eiga->vdone = eiga->adone = 0;
    eiga->from = time;
    eiga->vnext = eiga->anext = time;
    return 0;
}
