// A small face on FFmpeg for the player: open a file, take pictures and
// sound from it in order, seek. Written in C against FFmpeg's own headers
// because its structs change layout between versions, which a binding
// copied into Rust would silently get wrong.

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/channel_layout.h>
#include <libavutil/opt.h>
#include <libswresample/swresample.h>
#include <libswscale/swscale.h>
#include <limits.h>
#include <math.h>
#include <stdio.h>
#include <string.h>

typedef struct {
    int width, height;
    double duration;   // seconds; 0 when the file doesn't say
    int sound_rate;    // 0 without sound
    char video[32];    // codec names, for the log
    char sound[32];
} EigaInfo;

typedef struct {
    double time;       // seconds from the start of the file
    int width, height; // a picture's size as shown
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

static int fail(Eiga *eiga, const char *what, int code) {
    char why[128];
    av_strerror(code, why, sizeof why);
    snprintf(eiga->err, sizeof eiga->err, "%s: %s", what, why);
    return -1;
}

const char *eiga_error(Eiga *eiga) { return eiga->err; }

static int open_decoder(Eiga *eiga, int stream, AVCodecContext **out) {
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
Eiga *eiga_open(const char *path, EigaInfo *info, char *err, int err_len) {
    Eiga *eiga = av_mallocz(sizeof *eiga);
    if (!eiga)
        return NULL;
    av_log_set_level(AV_LOG_ERROR);
    eiga->vstream = eiga->astream = eiga->sstream = -1;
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
        r = open_decoder(eiga, eiga->vstream, &eiga->vdec);
    }
    if (r < 0) {
        fail(eiga, step, r);
        snprintf(err, err_len, "%s", eiga->err);
        eiga_close(eiga);
        return NULL;
    }
    // Sound that can't be decoded is left out: the picture still plays.
    eiga->astream = av_find_best_stream(eiga->fmt, AVMEDIA_TYPE_AUDIO, -1, eiga->vstream, NULL, 0);
    if (eiga->astream >= 0 && open_decoder(eiga, eiga->astream, &eiga->adec) < 0)
        eiga->astream = -1;
    for (unsigned i = 0; i < eiga->fmt->nb_streams; i++) {
        AVStream *st = eiga->fmt->streams[i];
        if ((int)i != eiga->vstream && (int)i != eiga->astream)
            st->discard = AVDISCARD_ALL;
        if (st->codecpar->codec_type == AVMEDIA_TYPE_SUBTITLE && eiga->subtitle_count < EIGA_MAX_SUBTITLES &&
            avcodec_find_decoder(st->codecpar->codec_id))
            eiga->subtitles[eiga->subtitle_count++] = i;
    }

    eiga->pkt = av_packet_alloc();
    eiga->vframe = av_frame_alloc();
    eiga->aframe = av_frame_alloc();
    eiga->out = av_frame_alloc();
    eiga->sws = sws_alloc_context();
    if (eiga->sws) {
        eiga->sws->flags = SWS_BILINEAR;
        eiga->sws->threads = 0;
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
        info->sound_rate = eiga->adec->sample_rate;
        snprintf(info->sound, sizeof info->sound, "%s", avcodec_get_name(eiga->adec->codec_id));
    }
    return eiga;
}

int eiga_subtitle_count(Eiga *eiga) { return eiga->subtitle_count; }

// Describe subtitle track `n` for a menu: its language and title.
void eiga_subtitle_name(Eiga *eiga, int n, char *name, int len) {
    AVStream *st = eiga->fmt->streams[eiga->subtitles[n]];
    const AVDictionaryEntry *lang = av_dict_get(st->metadata, "language", NULL, 0);
    const AVDictionaryEntry *title = av_dict_get(st->metadata, "title", NULL, 0);
    if (lang && title)
        snprintf(name, len, "%s - %s", lang->value, title->value);
    else if (lang || title)
        snprintf(name, len, "%s", lang ? lang->value : title->value);
    else
        snprintf(name, len, "Track %d", n + 1);
}

// Decode subtitle track `n` from here on, or none when `n` is negative.
int eiga_subtitle_select(Eiga *eiga, int n) {
    if (eiga->sstream >= 0)
        eiga->fmt->streams[eiga->sstream]->discard = AVDISCARD_ALL;
    avcodec_free_context(&eiga->sdec);
    eiga->sstream = -1;
    if (n < 0 || n >= eiga->subtitle_count)
        return 0;
    int r = open_decoder(eiga, eiga->subtitles[n], &eiga->sdec);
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
        int r = swr_alloc_set_opts2(&eiga->swr, &stereo, AV_SAMPLE_FMT_FLT, f->sample_rate,
                                    &f->ch_layout, f->format, f->sample_rate, 0, NULL);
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
                shown_size(eiga, f, &item->width, &item->height);
                return 1;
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

// Write the picture eiga_next just returned as RGBA into `dst`, which holds
// `width * height * 4` bytes of the size eiga_next gave. Whatever the file's
// colours, the result is for a standard screen: wide-range (HDR) pictures
// are brought into range here.
int eiga_picture(Eiga *eiga, uint8_t *dst, int width, int height) {
    AVFrame *src = eiga->vframe, *out = eiga->out;
    av_frame_unref(out);
    out->format = AV_PIX_FMT_RGBA;
    out->width = width;
    out->height = height;
    out->color_range = AVCOL_RANGE_JPEG;
    out->colorspace = AVCOL_SPC_RGB;
    // A picture that says nothing of its colours passes through as it is.
    int wide = src->color_trc == AVCOL_TRC_SMPTE2084 || src->color_trc == AVCOL_TRC_ARIB_STD_B67;
    if (wide || src->color_primaries == AVCOL_PRI_BT2020) {
        out->color_primaries = AVCOL_PRI_BT709;
        out->color_trc = AVCOL_TRC_BT709;
        if (src->color_trc == AVCOL_TRC_UNSPECIFIED)
            src->color_trc = AVCOL_TRC_BT709;
    } else {
        out->color_primaries = src->color_primaries;
        out->color_trc = src->color_trc;
    }
    out->buf[0] = av_buffer_create(dst, (size_t)width * height * 4, keep, NULL, 0);
    if (!out->buf[0])
        return fail(eiga, "picture", AVERROR(ENOMEM));
    out->data[0] = dst;
    out->linesize[0] = width * 4;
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
    eiga->draining = eiga->vdone = eiga->adone = 0;
    eiga->from = time;
    eiga->vnext = eiga->anext = time;
    return 0;
}
