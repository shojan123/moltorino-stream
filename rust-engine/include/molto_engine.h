#pragma once

#include <cstddef>
#include <cstdint>

extern "C" {

struct MoltoPlayer;

struct MoltoTelemetry {
    int32_t width;
    int32_t height;
    float fps;
    uint32_t latency_ms;
    int32_t is_live;
    char quality[32];
    char status[48];
};

struct MoltoTimeline {
    uint64_t start_ms;
    uint64_t position_ms;
    uint64_t end_ms;
    int32_t is_vod;
    int32_t is_seekable;
    int32_t is_behind_live;
};

int32_t molto_engine_init(const char *dll_search_dir);
void molto_engine_trim_memory(void);

MoltoPlayer *molto_player_create(
    int64_t hwnd,
    const char *channel_or_url,
    const char *quality,
    double volume,
    int32_t muted,
    int32_t hwdec,
    int32_t backend);

void molto_player_destroy(MoltoPlayer *p);
void molto_player_set_volume(MoltoPlayer *p, double vol);
void molto_player_set_mute(MoltoPlayer *p, int32_t muted);
void molto_player_set_paused(MoltoPlayer *p, int32_t paused);
void molto_player_set_hwdec(MoltoPlayer *p, int32_t enabled);
void molto_player_set_brightness(MoltoPlayer *p, double brightness);
void molto_player_set_hwnd(MoltoPlayer *p, int64_t hwnd);
double molto_player_get_avsync(MoltoPlayer *p);
int32_t molto_player_is_native(MoltoPlayer *p);
void molto_player_reload(MoltoPlayer *p, const char *quality, int32_t backend);
int32_t molto_player_cycle_quality(
    MoltoPlayer *p,
    int32_t backend,
    char *out_buf,
    size_t out_len);
void molto_player_tick(
    MoltoPlayer *p,
    int32_t auto_catchup,
    MoltoTelemetry *out);
int32_t molto_player_get_timeline(MoltoPlayer *p, MoltoTimeline *out);
int32_t molto_player_seek(MoltoPlayer *p, uint64_t target_ms);
int32_t molto_player_seek_relative(MoltoPlayer *p, int64_t delta_ms);
int32_t molto_player_seek_live(MoltoPlayer *p);

}  // extern "C"
