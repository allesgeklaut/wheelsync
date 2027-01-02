/* Plain-C wrapper around libgpod: everything that touches its structs or GLib.
 * Strings returned as `char *` (including `char **err`) are owned by the caller
 * and released with ws_string_free. `const char *` results are borrowed. */
#ifndef WHEELSYNC_SHIM_H
#define WHEELSYNC_SHIM_H

#include <stddef.h>
#include <stdint.h>

typedef struct ws_ipod ws_ipod;

/* What we may do with a generation. */
enum { WS_UNKNOWN = 0, WS_SUPPORTED = 1, WS_UNSUPPORTED = 2 };

typedef struct {
    uint64_t dbid;
    uint64_t size;
    const char *title;
    const char *artist;
    const char *album;
    int32_t track_no;
    int32_t disc_no;
    int32_t duration_ms;
    int32_t damaged; /* only set if ws_tracks was asked to check the files */
    int32_t has_cover;
} ws_track;

typedef struct {
    const char *title;
    const char *artist;
    const char *album;
    const char *albumartist; /* may be NULL */
    const char *genre;       /* may be NULL */
    const char *filetype;    /* human readable, e.g. "AAC audio file" */
    int32_t track_no;
    int32_t disc_no;
    int32_t year;
    int32_t duration_ms;
    int32_t bitrate_kbps;
    int32_t samplerate;
    int32_t compilation;
    int32_t is_mp3;
} ws_new_track;

/* A podcast episode to add. */
typedef struct {
    const char *title;
    const char *podcast; /* stored as the album, by which the Podcasts menu groups */
    const char *artist;
    const char *description; /* may be NULL */
    const char *filetype;
    const char *marker_url; /* stored as the podcast URL: whose episode this is */
    const char *marker_rss; /* stored as the podcast RSS URL: what was last agreed */
    int64_t released;       /* Unix seconds, 0 if unknown */
    uint32_t bookmark_ms;
    int32_t duration_ms;
    int32_t bitrate_kbps;
    int32_t samplerate;
    int32_t is_mp3;
} ws_new_episode;

typedef struct {
    uint64_t dbid;
    uint64_t size;
    const char *title;
    const char *podcast;
    const char *marker_url; /* "" if none */
    const char *marker_rss;
    uint32_t play_count;
    uint32_t bookmark_ms;
    int64_t played_at; /* Unix seconds, 0 if never */
    int32_t damaged;   /* only set if ws_episodes was asked to check the files */
} ws_episode;

void ws_string_free(char *s);

/* Full path of the existing iTunesDB, or NULL. */
char *ws_itunesdb_path(const char *mount);
char *ws_control_dir(const char *mount);
char *ws_music_dir(const char *mount);
char *ws_artwork_dir(const char *mount);

/* Model class according to the files on the iPod. Writes nothing. */
int32_t ws_detect(const char *mount);
/* ModelNumStr ("M...") for a 5th (second == 0) or 5.5th generation video iPod. */
char *ws_video_model_number(int32_t second);

/* Parse the database found under parse_mount, then treat it as belonging to
 * mount. model_number, if not NULL, is set in memory only. */
ws_ipod *ws_open(const char *parse_mount, const char *mount, const char *model_number, char **err);
void ws_free(ws_ipod *h);

int32_t ws_class(const ws_ipod *h);
char *ws_model_name(const ws_ipod *h);
int32_t ws_supports_artwork(const ws_ipod *h);
/* Tracks flagged as having artwork, and tracks for which artwork was read. */
void ws_artwork_counts(const ws_ipod *h, uint32_t *flagged, uint32_t *loaded);

/* Songs only: no videos, audiobooks or anything that is a podcast. Free the array with ws_tracks_free; strings are borrowed from h.
 * With check_files, `damaged` says that the audio file is missing or shorter than
 * the database says, which takes one stat per song. */
ws_track *ws_tracks(const ws_ipod *h, int32_t check_files, size_t *count);
void ws_tracks_free(ws_track *tracks);

/* Copy source onto the iPod and add it. suffix_name only supplies the file
 * extension. On success *dest is the new file. A bad artwork file is ignored. */
int32_t ws_add(ws_ipod *h, const ws_new_track *t, const char *source, const char *suffix_name,
               const char *artwork, uint64_t *dbid, char **dest, char **err);
/* Spoken audio goes in the master playlist. Only podcasts also go into the
 * Podcasts playlist, which is created if there is none. */
int32_t ws_add_episode(ws_ipod *h, const ws_new_episode *e, int32_t book, const char *source,
                       const char *suffix_name, const char *artwork, uint64_t *dbid, char **dest,
                       char **err);
/* All episodes, or all audiobooks if books is set. Free with ws_episodes_free; strings
 * are borrowed from h. */
ws_episode *ws_episodes(const ws_ipod *h, int32_t check_files, int32_t books, size_t *count);
void ws_episodes_free(ws_episode *episodes);
/* Set the resume position and the sync marker (podcast RSS or book grouping). */
int32_t ws_set_bookmark(ws_ipod *h, uint64_t dbid, uint32_t bookmark_ms, const char *marker_rss,
                        char **err);
/* Put the image on a track, changing nothing else about it. 1: done; 0: the image
 * cannot be decoded and the track is untouched; -1: there is no such track. */
int32_t ws_set_cover(ws_ipod *h, uint64_t dbid, const char *artwork, char **err);
/* Give track `to` the rating, play history and resume position of `from`, and its
 * places in the playlists. `from` itself stays where it is in the master playlist. */
int32_t ws_inherit(ws_ipod *h, uint64_t from, uint64_t to, char **err);
/* *path is the audio file that may be deleted after writing, or NULL. */
int32_t ws_remove(ws_ipod *h, uint64_t dbid, char **path, char **err);

/* 0: nothing written; 1: written and flushed; 2: written but flushing failed. */
int32_t ws_write(ws_ipod *h, char **err);

int32_t ws_statvfs(const char *path, uint64_t *total, uint64_t *avail, char **err);
int32_t ws_syncfs(const char *path, char **err);

/* Test support only. */
int32_t ws_test_init(const char *mount, const char *model_number, char **err);
int32_t ws_test_add_playlist(ws_ipod *h, const char *name, const uint64_t *dbids, size_t n);
/* Number of members, or -1 if there is no such playlist. */
int64_t ws_test_playlist(const ws_ipod *h, const char *name, uint64_t *dbids, size_t cap);
/* Turn the playlist of that name into the Podcasts playlist. */
int32_t ws_test_set_podcasts(ws_ipod *h, const char *name);
/* The dbids in the order of the track list, which a Play Counts file follows.
 * Returns how many tracks there are. */
size_t ws_test_order(const ws_ipod *h, uint64_t *dbids, size_t cap);
int32_t ws_test_set_int(ws_ipod *h, uint64_t dbid, const char *field, int64_t value);
int64_t ws_test_get_int(const ws_ipod *h, uint64_t dbid, const char *field);
char *ws_test_get_string(const ws_ipod *h, uint64_t dbid, const char *field);
/* Read the stored thumbnail nearest to size x size from the .ithmb files and
 * sample it a quarter and three quarters of the way down. */
int32_t ws_test_cover(const ws_ipod *h, uint64_t dbid, int32_t size, int32_t *width,
                      int32_t *height, uint8_t top[3], uint8_t bottom[3]);

#endif
