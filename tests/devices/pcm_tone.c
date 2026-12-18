/* pcm_tone: the audio cases' guest program (tests/devices/run_audio.py). Raw ALSA PCM ioctls on a playback device with
 * the kernel's UAPI headers only (no alsa-lib), built static for x86-64 by testkit/inputs.py's static_program().
 *
 *   pcm_tone DEVICE LEFT_HZ RIGHT_HZ SECONDS
 *
 * Opens DEVICE (/dev/snd/pcmC0D0p), sets S16_LE, 2 channels, RATE Hz, interleaved writes, PERIOD frames a period and
 * PERIODS periods a buffer (PERIOD x 4 bytes is a multiple of 128, as snd_hda_intel asks); writes SECONDS of a sine at
 * LEFT_HZ on the left channel and RIGHT_HZ on the right (amplitude AMPLITUDE, phase 0 at the first frame), then one
 * buffer of silence, so the data the controller fetches after the tone (up to the drain's stop) is silence, then
 * drains. An underrun (EPIPE) is counted and recovered by PREPARE, the tone going on where it was. Prints
 * "TONE-START ..." before the first write and "TONE-DONE frames=N xruns=K" after the drain; "TONE-FAIL ..." on an error.
 */
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <math.h>
#include <sound/asound.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#define RATE 48000
#define CHANNELS 2
#define PERIOD 6144                 /* frames: 24576 bytes, 192 x 128 */
#define PERIODS 4                   /* a 0.512 s buffer */
#define AMPLITUDE 16384

static void fail(const char *what) {
    printf("TONE-FAIL %s: %s\n", what, strerror(errno));
    fflush(stdout);
    exit(1);
}

static struct snd_mask *mask(struct snd_pcm_hw_params *p, int n) {
    return &p->masks[n - SNDRV_PCM_HW_PARAM_FIRST_MASK];
}

static struct snd_interval *interval(struct snd_pcm_hw_params *p, int n) {
    return &p->intervals[n - SNDRV_PCM_HW_PARAM_FIRST_INTERVAL];
}

static void set_mask(struct snd_pcm_hw_params *p, int n, unsigned bit) {
    struct snd_mask *m = mask(p, n);
    memset(m, 0, sizeof *m);
    m->bits[bit >> 5] = 1u << (bit & 31);
}

static void set_exact(struct snd_pcm_hw_params *p, int n, unsigned v) {
    struct snd_interval *i = interval(p, n);
    i->min = i->max = v;
    i->openmin = i->openmax = 0;
    i->integer = 1;
}

/* Writes `frames` frames of `buf`, recovering underruns; returns the frames written. */
static long write_all(int fd, int16_t *buf, long frames, unsigned *xruns) {
    long done = 0;
    while (done < frames) {
        struct snd_xferi x = {.buf = buf + done * CHANNELS, .frames = frames - done};
        if (ioctl(fd, SNDRV_PCM_IOCTL_WRITEI_FRAMES, &x) < 0) {
            if (errno == EPIPE) {
                ++*xruns;
                if (ioctl(fd, SNDRV_PCM_IOCTL_PREPARE) < 0) fail("PREPARE after an underrun");
                continue;
            }
            if (errno == EINTR || errno == EAGAIN) continue;
            fail("WRITEI_FRAMES");
        }
        done += x.result;
    }
    return done;
}

int main(int argc, char **argv) {
    if (argc != 5) {
        fprintf(stderr, "usage: pcm_tone DEVICE LEFT_HZ RIGHT_HZ SECONDS\n");
        return 2;
    }
    double hz[CHANNELS] = {atof(argv[2]), atof(argv[3])};
    long total = (long)(atof(argv[4]) * RATE);
    int fd = open(argv[1], O_RDWR);
    if (fd < 0) fail(argv[1]);

    struct snd_pcm_hw_params p;
    memset(&p, 0, sizeof p);
    for (int n = SNDRV_PCM_HW_PARAM_FIRST_MASK; n <= SNDRV_PCM_HW_PARAM_LAST_MASK; n++)
        memset(mask(&p, n), 0xff, sizeof(struct snd_mask));
    for (int n = SNDRV_PCM_HW_PARAM_FIRST_INTERVAL; n <= SNDRV_PCM_HW_PARAM_LAST_INTERVAL; n++) {
        interval(&p, n)->min = 0;
        interval(&p, n)->max = UINT_MAX;
    }
    p.rmask = ~0u;
    set_mask(&p, SNDRV_PCM_HW_PARAM_ACCESS, SNDRV_PCM_ACCESS_RW_INTERLEAVED);
    set_mask(&p, SNDRV_PCM_HW_PARAM_FORMAT, SNDRV_PCM_FORMAT_S16_LE);
    set_mask(&p, SNDRV_PCM_HW_PARAM_SUBFORMAT, SNDRV_PCM_SUBFORMAT_STD);
    set_exact(&p, SNDRV_PCM_HW_PARAM_CHANNELS, CHANNELS);
    set_exact(&p, SNDRV_PCM_HW_PARAM_RATE, RATE);
    set_exact(&p, SNDRV_PCM_HW_PARAM_PERIOD_SIZE, PERIOD);
    set_exact(&p, SNDRV_PCM_HW_PARAM_PERIODS, PERIODS);
    if (ioctl(fd, SNDRV_PCM_IOCTL_HW_PARAMS, &p) < 0) fail("HW_PARAMS");
    if (ioctl(fd, SNDRV_PCM_IOCTL_PREPARE) < 0) fail("PREPARE");

    static int16_t buf[PERIOD * CHANNELS];
    unsigned xruns = 0;
    long frames = 0;
    printf("TONE-START left=%g right=%g frames=%ld period=%d periods=%d\n", hz[0], hz[1], total, PERIOD, PERIODS);
    fflush(stdout);
    while (frames < total) {
        long n = total - frames < PERIOD ? total - frames : PERIOD;
        for (long i = 0; i < n; i++)
            for (int c = 0; c < CHANNELS; c++) {
                /* the phase from the frame number modulo one second, exact for whole-hertz tones */
                long f = (frames + i) % RATE;
                buf[i * CHANNELS + c] = (int16_t)lrint(AMPLITUDE * sin(2 * M_PI * hz[c] * f / RATE));
            }
        frames += write_all(fd, buf, n, &xruns);
    }
    memset(buf, 0, sizeof buf);
    for (int i = 0; i < PERIODS; i++) write_all(fd, buf, PERIOD, &xruns);
    if (ioctl(fd, SNDRV_PCM_IOCTL_DRAIN) < 0) fail("DRAIN");
    close(fd);
    printf("TONE-DONE frames=%ld xruns=%u\n", frames, xruns);
    fflush(stdout);
    return 0;
}
