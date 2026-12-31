#define _GNU_SOURCE /* syncfs */
#include "shim.h"

#include <errno.h>
#include <fcntl.h>
#include <gdk-pixbuf/gdk-pixbuf.h>
#include <gpod/itdb.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <time.h>
#include <unistd.h>

/* Larger than any cover format of the supported iPods. */
#define ART_MAX 320

struct ws_ipod {
    Itdb_iTunesDB *itdb;
    /* SHA-1 of the image file -> decoded GdkPixbuf, shared by an album's tracks. */
    GHashTable *art;
};

/* ---- helpers ---------------------------------------------------------- */

/* libgpod and gdk-pixbuf log to stderr, which would garble the TUI. */
static void drop_log(const gchar *domain, GLogLevelFlags level, const gchar *msg, gpointer data) {
    (void)domain;
    (void)level;
    (void)msg;
    (void)data;
}

static void drop_print(const gchar *msg) { (void)msg; }

static void quiet(void) {
    static gsize done = 0;
    if (g_once_init_enter(&done)) {
        if (!g_getenv("WHEELSYNC_GPOD_DEBUG")) {
            g_log_set_default_handler(drop_log, NULL);
            g_set_print_handler(drop_print);
            g_set_printerr_handler(drop_print);
        }
        g_once_init_leave(&done, 1);
    }
}

/* Store a message in *err and consume gerr. */
static void set_error(char **err, const char *what, GError *gerr) {
    if (err) {
        *err = gerr ? g_strdup_printf("%s: %s", what, gerr->message) : g_strdup(what);
    }
    g_clear_error(&gerr);
}

static void set_errno(char **err, const char *what) {
    if (err) {
        *err = g_strdup_printf("%s: %s", what, g_strerror(errno));
    }
}

void ws_string_free(char *s) { g_free(s); }

static Itdb_Track *find_track(const ws_ipod *h, uint64_t dbid) {
    for (GList *l = h->itdb->tracks; l; l = l->next) {
        Itdb_Track *t = l->data;
        if (t->dbid == dbid) {
            return t;
        }
    }
    return NULL;
}

/* ---- paths ------------------------------------------------------------ */

char *ws_itunesdb_path(const char *mount) {
    quiet();
    return itdb_get_itunesdb_path(mount);
}

char *ws_control_dir(const char *mount) {
    quiet();
    return itdb_get_control_dir(mount);
}

char *ws_music_dir(const char *mount) {
    quiet();
    return itdb_get_music_dir(mount);
}

char *ws_artwork_dir(const char *mount) {
    quiet();
    return itdb_get_artwork_dir(mount);
}

/* ---- model ------------------------------------------------------------ */

static int32_t classify(const Itdb_Device *device) {
    const Itdb_IpodInfo *info = device ? itdb_device_get_ipod_info(device) : NULL;
    if (!info) {
        return WS_UNKNOWN;
    }
    switch (info->ipod_generation) {
    case ITDB_IPOD_GENERATION_UNKNOWN:
        return WS_UNKNOWN;
    case ITDB_IPOD_GENERATION_FIRST:
    case ITDB_IPOD_GENERATION_SECOND:
    case ITDB_IPOD_GENERATION_THIRD:
    case ITDB_IPOD_GENERATION_FOURTH:
    case ITDB_IPOD_GENERATION_PHOTO:
    case ITDB_IPOD_GENERATION_MOBILE:
    case ITDB_IPOD_GENERATION_MINI_1:
    case ITDB_IPOD_GENERATION_MINI_2:
    case ITDB_IPOD_GENERATION_NANO_1:
    case ITDB_IPOD_GENERATION_NANO_2:
    case ITDB_IPOD_GENERATION_VIDEO_1:
    case ITDB_IPOD_GENERATION_VIDEO_2:
        return WS_SUPPORTED;
    default:
        /* Hashed databases (Classic, Nano 3G+, iOS) and Shuffles (iTunesSD). */
        return WS_UNSUPPORTED;
    }
}

int32_t ws_detect(const char *mount) {
    quiet();
    Itdb_Device *device = itdb_device_new();
    if (!device) {
        return WS_UNKNOWN;
    }
    itdb_device_set_mountpoint(device, mount);
    int32_t class = classify(device);
    itdb_device_free(device);
    return class;
}

char *ws_video_model_number(int32_t second) {
    const Itdb_IpodGeneration wanted =
        second ? ITDB_IPOD_GENERATION_VIDEO_2 : ITDB_IPOD_GENERATION_VIDEO_1;
    for (const Itdb_IpodInfo *i = itdb_info_get_ipod_info_table(); i && i->model_number; i++) {
        if (i->ipod_generation == wanted) {
            /* libgpod strips one leading letter from ModelNumStr. */
            return g_strdup_printf("M%s", i->model_number);
        }
    }
    return NULL;
}

/* ---- open / close ----------------------------------------------------- */

ws_ipod *ws_open(const char *parse_mount, const char *mount, const char *model_number,
                 char **err) {
    quiet();
    GError *gerr = NULL;
    Itdb_iTunesDB *itdb = itdb_parse(parse_mount, &gerr);
    if (!itdb) {
        set_error(err, "cannot read the iPod database", gerr);
        return NULL;
    }
    g_clear_error(&gerr);
    if (strcmp(parse_mount, mount) != 0) {
        itdb_set_mountpoint(itdb, mount);
    }
    if (!itdb->device) {
        set_error(err, "libgpod returned no device information", NULL);
        itdb_free(itdb);
        return NULL;
    }
    if (model_number) {
        itdb_device_set_sysinfo(itdb->device, "ModelNumStr", model_number);
    }
    ws_ipod *h = g_new0(ws_ipod, 1);
    h->itdb = itdb;
    h->art = g_hash_table_new_full(g_str_hash, g_str_equal, g_free, g_object_unref);
    return h;
}

void ws_free(ws_ipod *h) {
    if (h) {
        itdb_free(h->itdb);
        g_hash_table_destroy(h->art);
        g_free(h);
    }
}

int32_t ws_class(const ws_ipod *h) { return classify(h->itdb->device); }

char *ws_model_name(const ws_ipod *h) {
    const Itdb_IpodInfo *info = itdb_device_get_ipod_info(h->itdb->device);
    if (!info || info->ipod_generation == ITDB_IPOD_GENERATION_UNKNOWN) {
        return g_strdup("Unknown iPod");
    }
    return g_strdup_printf("iPod %s",
                           itdb_info_get_ipod_generation_string(info->ipod_generation));
}

int32_t ws_supports_artwork(const ws_ipod *h) {
    return itdb_device_supports_artwork(h->itdb->device) ? 1 : 0;
}

void ws_artwork_counts(const ws_ipod *h, uint32_t *flagged, uint32_t *loaded) {
    *flagged = 0;
    *loaded = 0;
    for (GList *l = h->itdb->tracks; l; l = l->next) {
        Itdb_Track *t = l->data;
        if (t->has_artwork == 1) {
            ++*flagged;
        }
        if (itdb_track_has_thumbnails(t)) {
            ++*loaded;
        }
    }
}

/* ---- tracks ----------------------------------------------------------- */

/* Starts the podcast URL of the episodes wheelsync added. */
#define MARKER "wheelsync:"

static int has_marker(const Itdb_Track *t) {
    return t->podcasturl && g_str_has_prefix(t->podcasturl, MARKER);
}

/* The members of every Podcasts playlist, whoever put them there. */
static GHashTable *podcast_members(const ws_ipod *h) {
    GHashTable *members = g_hash_table_new(g_direct_hash, g_direct_equal);
    for (GList *l = h->itdb->playlists; l; l = l->next) {
        Itdb_Playlist *pl = l->data;
        if (itdb_playlist_is_podcasts(pl)) {
            for (GList *m = pl->members; m; m = m->next) {
                g_hash_table_add(members, m->data);
            }
        }
    }
    return members;
}

static int is_episode(const Itdb_Track *t, GHashTable *members) {
    return (t->mediatype & ITDB_MEDIATYPE_PODCAST) || has_marker(t) ||
           g_hash_table_contains(members, t);
}

static int is_song(const Itdb_Track *t, GHashTable *members) {
    /* Not videos, podcasts or audiobooks. */
    return (t->mediatype == 0 || t->mediatype == ITDB_MEDIATYPE_AUDIO) && !is_episode(t, members);
}

/* Is the audio file missing, or shorter than the database says? Longer files and
 * unknown sizes are fine: other programs may record sizes loosely. So is anything
 * we cannot find out, such as after a read error. */
static int is_damaged(const ws_ipod *h, Itdb_Track *t) {
    if (!t->ipod_path || !*t->ipod_path) {
        return 1;
    }
    gchar *relative = g_strdup(t->ipod_path);
    itdb_filename_ipod2fs(relative);
    gchar *path = g_build_filename(itdb_get_mountpoint(h->itdb), relative, NULL);
    g_free(relative);
    struct stat st;
    int error = stat(path, &st) == 0 ? 0 : errno;
    g_free(path);
    if (error == ENOENT) {
        /* Ask libgpod, which resolves paths its own (slower) way, before calling it
         * missing. Differences in case are already ignored by a FAT mount. */
        path = itdb_filename_on_ipod(t);
        if (path) {
            error = stat(path, &st) == 0 ? 0 : errno;
            g_free(path);
        }
    }
    if (error) {
        return error == ENOENT;
    }
    return !S_ISREG(st.st_mode) || (uint64_t)st.st_size < (uint64_t)t->size;
}

ws_track *ws_tracks(const ws_ipod *h, int32_t check_files, size_t *count) {
    *count = 0;
    ws_track *out = g_new0(ws_track, g_list_length(h->itdb->tracks) + 1);
    GHashTable *members = podcast_members(h);
    for (GList *l = h->itdb->tracks; l; l = l->next) {
        Itdb_Track *t = l->data;
        if (!is_song(t, members)) {
            continue;
        }
        ws_track *o = &out[(*count)++];
        o->dbid = t->dbid;
        o->size = t->size;
        o->title = t->title ? t->title : "";
        o->artist = t->artist ? t->artist : "";
        o->album = t->album ? t->album : "";
        o->track_no = t->track_nr;
        o->disc_no = t->cd_nr;
        o->duration_ms = t->tracklen;
        o->damaged = check_files && is_damaged(h, t);
        o->has_cover = itdb_track_has_thumbnails(t) ? 1 : 0;
    }
    g_hash_table_destroy(members);
    return out;
}

void ws_tracks_free(ws_track *tracks) { g_free(tracks); }

ws_episode *ws_episodes(const ws_ipod *h, int32_t check_files, int32_t books, size_t *count) {
    *count = 0;
    ws_episode *out = g_new0(ws_episode, g_list_length(h->itdb->tracks) + 1);
    GHashTable *members = podcast_members(h);
    for (GList *l = h->itdb->tracks; l; l = l->next) {
        Itdb_Track *t = l->data;
        if (books ? t->mediatype != ITDB_MEDIATYPE_AUDIOBOOK : !is_episode(t, members)) {
            continue;
        }
        ws_episode *o = &out[(*count)++];
        o->dbid = t->dbid;
        o->size = t->size;
        o->title = t->title ? t->title : "";
        o->podcast = t->album ? t->album : "";
        const char *identity = books ? t->comment : t->podcasturl;
        const char *baseline = books ? t->grouping : t->podcastrss;
        o->marker_url = identity ? identity : "";
        o->marker_rss = baseline ? baseline : "";
        o->play_count = t->playcount;
        o->bookmark_ms = t->bookmark_time;
        o->played_at = (int64_t)t->time_played;
        o->damaged = check_files && is_damaged(h, t);
    }
    g_hash_table_destroy(members);
    return out;
}

void ws_episodes_free(ws_episode *episodes) { g_free(episodes); }

/* 0 if the image cannot be read or decoded; the track is then left alone. */
static int set_artwork(ws_ipod *h, Itdb_Track *track, const char *path) {
    gchar *data = NULL;
    gsize len = 0;
    if (!g_file_get_contents(path, &data, &len, NULL)) {
        return 0;
    }
    gchar *key = g_compute_checksum_for_data(G_CHECKSUM_SHA1, (const guchar *)data, len);
    g_free(data);
    GdkPixbuf *pixbuf = g_hash_table_lookup(h->art, key);
    if (pixbuf) {
        g_free(key);
    } else {
        /* Decode now: the file may be gone by the time the database is saved. */
        GError *gerr = NULL;
        pixbuf = gdk_pixbuf_new_from_file_at_scale(path, ART_MAX, ART_MAX, TRUE, &gerr);
        g_clear_error(&gerr);
        if (!pixbuf) {
            g_free(key);
            return 0;
        }
        g_hash_table_insert(h->art, key, pixbuf);
    }
    return itdb_track_set_thumbnails_from_pixbuf(track, pixbuf) ? 1 : 0;
}

static int copy_to_ipod(ws_ipod *h, Itdb_Track *track, const char *source,
                        const char *suffix_name, char **dest_out, char **err) {
    const gchar *mount = itdb_get_mountpoint(h->itdb);
    GError *gerr = NULL;
    gchar *dest = itdb_cp_get_dest_filename(track, mount, suffix_name, &gerr);
    if (!dest) {
        set_error(err, "cannot choose a file name on the iPod", gerr);
        return 0;
    }
    struct stat from, to;
    if (!itdb_cp(source, dest, &gerr)) {
        set_error(err, "copying to the iPod failed", gerr);
    } else if (stat(source, &from) != 0 || stat(dest, &to) != 0) {
        set_errno(err, "cannot check the copied file");
    } else if (from.st_size != to.st_size) {
        set_error(err, "the file on the iPod is incomplete", NULL);
    } else if (!itdb_cp_finalize(track, mount, dest, &gerr)) {
        set_error(err, "cannot register the copied file", gerr);
    } else {
        *dest_out = dest;
        return 1;
    }
    unlink(dest);
    g_free(dest);
    return 0;
}

/* The master playlist, which every track has to be in. */
static Itdb_Playlist *master_playlist(const ws_ipod *h, char **err) {
    Itdb_Playlist *mpl = h->itdb->playlists ? itdb_playlist_mpl(h->itdb) : NULL;
    if (!mpl) {
        set_error(err, "the iPod database has no master playlist", NULL);
    }
    return mpl;
}

/* The fields every new track has. */
static Itdb_Track *new_track(char **err) {
    Itdb_Track *t = itdb_track_new();
    if (!t) {
        set_error(err, "out of memory", NULL);
        return NULL;
    }
    t->time_added = time(NULL);
    t->time_modified = t->time_added;
    t->visible = 1;
    return t;
}

/* Put a filled-in track into the database and its playlists, copy its file and give
 * it a cover. On failure nothing is left of it. Takes over `t`. */
static int32_t insert_track(ws_ipod *h, Itdb_Track *t, Itdb_Playlist *mpl, Itdb_Playlist *also,
                            const char *source, const char *suffix_name, const char *artwork,
                            uint64_t *dbid, char **dest, char **err) {
    /* Assigns a random, unique, non-zero dbid. */
    itdb_track_add(h->itdb, t, -1);
    itdb_playlist_add_track(mpl, t, -1);
    if (also) {
        itdb_playlist_add_track(also, t, -1);
    }

    if (t->dbid == 0) {
        set_error(err, "libgpod assigned no track id", NULL);
    } else if (copy_to_ipod(h, t, source, suffix_name, dest, err)) {
        /* Best effort: a track without a cover is better than no track. */
        if (artwork && itdb_device_supports_artwork(h->itdb->device)) {
            set_artwork(h, t, artwork);
        }
        *dbid = t->dbid;
        return 1;
    }
    if (also) {
        itdb_playlist_remove_track(also, t);
    }
    itdb_playlist_remove_track(mpl, t);
    itdb_track_remove(t);
    return 0;
}

int32_t ws_add(ws_ipod *h, const ws_new_track *n, const char *source, const char *suffix_name,
               const char *artwork, uint64_t *dbid, char **dest, char **err) {
    *dest = NULL;
    *dbid = 0;
    Itdb_Playlist *mpl = master_playlist(h, err);
    Itdb_Track *t = mpl ? new_track(err) : NULL;
    if (!t) {
        return 0;
    }
    t->title = g_strdup(n->title);
    t->artist = g_strdup(n->artist);
    t->album = g_strdup(n->album);
    t->albumartist = g_strdup(n->albumartist);
    t->genre = g_strdup(n->genre);
    /* Set before itdb_track_add: libgpod derives format flags from it. */
    t->filetype = g_strdup(n->filetype);
    t->track_nr = n->track_no;
    t->cd_nr = n->disc_no;
    t->year = n->year;
    t->tracklen = n->duration_ms;
    t->bitrate = n->bitrate_kbps;
    t->samplerate = (guint16)CLAMP(n->samplerate, 0, G_MAXUINT16);
    t->compilation = n->compilation ? 1 : 0;
    t->type2 = n->is_mp3 ? 1 : 0;
    t->mediatype = ITDB_MEDIATYPE_AUDIO;
    return insert_track(h, t, mpl, NULL, source, suffix_name, artwork, dbid, dest, err);
}

int32_t ws_add_episode(ws_ipod *h, const ws_new_episode *e, int32_t book, const char *source,
                       const char *suffix_name, const char *artwork, uint64_t *dbid, char **dest,
                       char **err) {
    *dest = NULL;
    *dbid = 0;
    Itdb_Playlist *mpl = master_playlist(h, err);
    if (!mpl) {
        return 0;
    }
    Itdb_Playlist *podcasts = book ? NULL : itdb_playlist_podcasts(h->itdb);
    if (!book && !podcasts) {
        podcasts = itdb_playlist_new("Podcasts", FALSE);
        itdb_playlist_set_podcasts(podcasts);
        itdb_playlist_add(h->itdb, podcasts, -1);
    }
    Itdb_Track *t = new_track(err);
    if (!t) {
        return 0;
    }
    t->title = g_strdup(e->title);
    t->artist = g_strdup(e->artist);
    t->album = g_strdup(e->podcast);
    t->genre = g_strdup(book ? "Audiobook" : "Podcast");
    t->description = g_strdup(e->description);
    if (book) {
        /* Podcast fields would make the firmware and wheelsync treat it as an episode. */
        t->comment = g_strdup(e->marker_url);
        t->grouping = g_strdup(e->marker_rss);
    } else {
        t->podcasturl = g_strdup(e->marker_url);
        t->podcastrss = g_strdup(e->marker_rss);
    }
    t->filetype = g_strdup(e->filetype);
    t->tracklen = e->duration_ms;
    t->bitrate = e->bitrate_kbps;
    t->samplerate = (guint16)CLAMP(e->samplerate, 0, G_MAXUINT16);
    t->type2 = e->is_mp3 ? 1 : 0;
    t->time_released = (time_t)e->released;
    t->bookmark_time = e->bookmark_ms;
    t->mediatype = book ? ITDB_MEDIATYPE_AUDIOBOOK : ITDB_MEDIATYPE_PODCAST;
    /* As gtkpod, Banshee and Rhythmbox set up podcasts: resume where left off, not
     * in song shuffle, "Now Playing" shows title and podcast, and a bullet until it
     * has been played. */
    t->remember_playback_position = 1;
    t->skip_when_shuffling = 1;
    t->flag4 = book ? 0 : 1;
    t->mark_unplayed = 2;
    return insert_track(h, t, mpl, podcasts, source, suffix_name, artwork, dbid, dest, err);
}

int32_t ws_set_bookmark(ws_ipod *h, uint64_t dbid, uint32_t bookmark_ms, const char *marker_rss,
                        char **err) {
    Itdb_Track *t = find_track(h, dbid);
    if (!t) {
        set_error(err, "no such track on the iPod", NULL);
        return 0;
    }
    t->bookmark_time = bookmark_ms;
    gchar **baseline = t->mediatype == ITDB_MEDIATYPE_AUDIOBOOK ? &t->grouping : &t->podcastrss;
    g_free(*baseline);
    *baseline = g_strdup(marker_rss);
    return 1;
}

int32_t ws_set_cover(ws_ipod *h, uint64_t dbid, const char *artwork, char **err) {
    Itdb_Track *t = find_track(h, dbid);
    if (!t) {
        set_error(err, "no such track on the iPod", NULL);
        return -1;
    }
    return set_artwork(h, t, artwork);
}

int32_t ws_inherit(ws_ipod *h, uint64_t from_dbid, uint64_t to_dbid, char **err) {
    Itdb_Track *from = find_track(h, from_dbid);
    Itdb_Track *to = find_track(h, to_dbid);
    if (!from || !to) {
        set_error(err, "no such track on the iPod", NULL);
        return 0;
    }
    to->rating = from->rating;
    to->app_rating = from->app_rating;
    to->playcount = from->playcount;
    to->playcount2 = from->playcount2;
    to->recent_playcount = from->recent_playcount;
    to->time_played = from->time_played;
    to->skipcount = from->skipcount;
    to->recent_skipcount = from->recent_skipcount;
    to->last_skipped = from->last_skipped;
    to->time_added = from->time_added;
    to->checked = from->checked;
    to->volume = from->volume;
    to->bookmark_time = from->bookmark_time;
    to->mark_unplayed = from->mark_unplayed;
    for (GList *l = h->itdb->playlists; l; l = l->next) {
        Itdb_Playlist *pl = l->data;
        /* The new track is in the master playlist already. */
        if (itdb_playlist_is_mpl(pl)) {
            continue;
        }
        /* A new episode is in the Podcasts playlist already: removing the old one
         * takes it out, and swapping would list the new one twice. */
        if (itdb_playlist_contains_track(pl, to) && itdb_playlist_is_podcasts(pl)) {
            continue;
        }
        for (GList *m = pl->members; m; m = m->next) {
            if (m->data == from) {
                m->data = to;
            }
        }
    }
    return 1;
}

int32_t ws_remove(ws_ipod *h, uint64_t dbid, char **path, char **err) {
    *path = NULL;
    Itdb_Track *t = find_track(h, dbid);
    if (!t) {
        set_error(err, "no such track on the iPod", NULL);
        return 0;
    }
    gchar *file = t->ipod_path ? itdb_filename_on_ipod(t) : NULL;
    gchar *ipod_path = g_strdup(t->ipod_path);
    for (GList *l = h->itdb->playlists; l; l = l->next) {
        Itdb_Playlist *pl = l->data;
        while (itdb_playlist_contains_track(pl, t)) {
            itdb_playlist_remove_track(pl, t);
        }
    }
    itdb_track_remove(t);
    /* Keep the file if another entry points at it. */
    for (GList *l = h->itdb->tracks; l && file; l = l->next) {
        const Itdb_Track *other = l->data;
        if (other->ipod_path && g_ascii_strcasecmp(other->ipod_path, ipod_path) == 0) {
            g_clear_pointer(&file, g_free);
        }
    }
    g_free(ipod_path);
    *path = file;
    return 1;
}

/* ---- write ------------------------------------------------------------ */

int32_t ws_syncfs(const char *path, char **err) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        set_errno(err, "cannot open the iPod to flush it");
        return 0;
    }
    int ok = syncfs(fd) == 0;
    if (!ok) {
        set_errno(err, "flushing to the iPod failed");
    }
    close(fd);
    return ok;
}

int32_t ws_write(ws_ipod *h, char **err) {
    const gchar *mount = itdb_get_mountpoint(h->itdb);
    /* The audio files must be on disk before the database refers to them. */
    if (!ws_syncfs(mount, err)) {
        return 0;
    }
    gchar *path = itdb_get_itunesdb_path(mount);
    if (!path) {
        set_error(err, "the iTunesDB has disappeared", NULL);
        return 0;
    }
    GError *gerr = NULL;
    itdb_start_sync(h->itdb);
    /* Not itdb_write: that also writes our in-memory model number to SysInfo. */
    gboolean ok = itdb_write_file(h->itdb, path, &gerr);
    g_free(path);
    if (ok) {
        g_clear_error(&gerr);
        /* The rest of what itdb_write does: Play Counts and On-The-Go lists have
         * been merged into the database and must not be imported twice. */
        itdb_rename_files(mount, &gerr);
        g_clear_error(&gerr);
        g_hash_table_remove_all(h->art);
    } else {
        set_error(err, "writing the iPod database failed", gerr);
    }
    itdb_stop_sync(h->itdb);
    if (!ok) {
        return 0;
    }
    return ws_syncfs(mount, err) ? 1 : 2;
}

int32_t ws_statvfs(const char *path, uint64_t *total, uint64_t *avail, char **err) {
    struct statvfs s;
    if (statvfs(path, &s) != 0) {
        set_errno(err, "cannot read the free space");
        return 0;
    }
    *total = (uint64_t)s.f_blocks * s.f_frsize;
    *avail = (uint64_t)s.f_bavail * s.f_frsize;
    return 1;
}

/* ---- test support ----------------------------------------------------- */

int32_t ws_test_init(const char *mount, const char *model_number, char **err) {
    quiet();
    GError *gerr = NULL;
    if (!itdb_init_ipod(mount, model_number, "test", &gerr)) {
        set_error(err, "itdb_init_ipod failed", gerr);
        return 0;
    }
    g_clear_error(&gerr);
    return 1;
}

int32_t ws_test_add_playlist(ws_ipod *h, const char *name, const uint64_t *dbids, size_t n) {
    Itdb_Playlist *pl = itdb_playlist_new(name, FALSE);
    itdb_playlist_add(h->itdb, pl, -1);
    for (size_t i = 0; i < n; i++) {
        Itdb_Track *t = find_track(h, dbids[i]);
        if (!t) {
            return 0;
        }
        itdb_playlist_add_track(pl, t, -1);
    }
    return 1;
}

int64_t ws_test_playlist(const ws_ipod *h, const char *name, uint64_t *dbids, size_t cap) {
    for (GList *l = h->itdb->playlists; l; l = l->next) {
        Itdb_Playlist *pl = l->data;
        if (!pl->name || strcmp(pl->name, name) != 0) {
            continue;
        }
        size_t n = 0;
        for (GList *m = pl->members; m; m = m->next, n++) {
            if (n < cap) {
                dbids[n] = ((Itdb_Track *)m->data)->dbid;
            }
        }
        return (int64_t)n;
    }
    return -1;
}

int32_t ws_test_set_podcasts(ws_ipod *h, const char *name) {
    for (GList *l = h->itdb->playlists; l; l = l->next) {
        Itdb_Playlist *pl = l->data;
        if (pl->name && strcmp(pl->name, name) == 0) {
            itdb_playlist_set_podcasts(pl);
            return 1;
        }
    }
    return 0;
}

size_t ws_test_order(const ws_ipod *h, uint64_t *dbids, size_t cap) {
    size_t n = 0;
    for (GList *l = h->itdb->tracks; l; l = l->next, n++) {
        if (n < cap) {
            dbids[n] = ((Itdb_Track *)l->data)->dbid;
        }
    }
    return n;
}

int32_t ws_test_set_int(ws_ipod *h, uint64_t dbid, const char *field, int64_t value) {
    Itdb_Track *t = find_track(h, dbid);
    if (!t) {
        return 0;
    }
    if (!strcmp(field, "playcount")) {
        t->playcount = (guint32)value;
    } else if (!strcmp(field, "rating")) {
        t->rating = (guint32)value;
    } else if (!strcmp(field, "mediatype")) {
        t->mediatype = (guint32)value;
    } else if (!strcmp(field, "skipcount")) {
        t->skipcount = (guint32)value;
    } else if (!strcmp(field, "time_added")) {
        t->time_added = (time_t)value;
    } else if (!strcmp(field, "size")) {
        t->size = (guint32)value;
    } else if (!strcmp(field, "bookmark_time")) {
        t->bookmark_time = (guint32)value;
    } else if (!strcmp(field, "mark_unplayed")) {
        t->mark_unplayed = (guint8)value;
    } else {
        return 0;
    }
    return 1;
}

int64_t ws_test_get_int(const ws_ipod *h, uint64_t dbid, const char *field) {
    const Itdb_Track *t = find_track(h, dbid);
    if (!t) {
        return -1;
    }
    const struct {
        const char *name;
        int64_t value;
    } fields[] = {
        {"playcount", t->playcount},     {"rating", t->rating},
        {"mediatype", t->mediatype},     {"year", t->year},
        {"compilation", t->compilation}, {"samplerate", t->samplerate},
        {"bitrate", t->bitrate},         {"time_added", (int64_t)t->time_added},
        {"has_artwork", t->has_artwork}, {"size", t->size},
        {"skipcount", t->skipcount},     {"time_modified", (int64_t)t->time_modified},
        {"bookmark_time", t->bookmark_time},
        {"mark_unplayed", t->mark_unplayed},
        {"remember_playback_position", t->remember_playback_position},
        {"skip_when_shuffling", t->skip_when_shuffling},
        {"flag4", t->flag4},
        {"time_played", (int64_t)t->time_played},
        {"time_released", (int64_t)t->time_released},
        {"duration_ms", t->tracklen},
    };
    for (size_t i = 0; i < G_N_ELEMENTS(fields); i++) {
        if (!strcmp(field, fields[i].name)) {
            return fields[i].value;
        }
    }
    return -1;
}

char *ws_test_get_string(const ws_ipod *h, uint64_t dbid, const char *field) {
    const Itdb_Track *t = find_track(h, dbid);
    if (!t) {
        return NULL;
    }
    if (!strcmp(field, "albumartist")) {
        return g_strdup(t->albumartist);
    } else if (!strcmp(field, "genre")) {
        return g_strdup(t->genre);
    } else if (!strcmp(field, "filetype")) {
        return g_strdup(t->filetype);
    } else if (!strcmp(field, "ipod_path")) {
        return g_strdup(t->ipod_path);
    } else if (!strcmp(field, "title")) {
        return g_strdup(t->title);
    } else if (!strcmp(field, "album")) {
        return g_strdup(t->album);
    } else if (!strcmp(field, "artist")) {
        return g_strdup(t->artist);
    } else if (!strcmp(field, "description")) {
        return g_strdup(t->description);
    } else if (!strcmp(field, "podcasturl")) {
        return g_strdup(t->podcasturl);
    } else if (!strcmp(field, "podcastrss")) {
        return g_strdup(t->podcastrss);
    }
    return NULL;
}

int32_t ws_test_cover(const ws_ipod *h, uint64_t dbid, int32_t size, int32_t *width,
                      int32_t *height, uint8_t top[3], uint8_t bottom[3]) {
    Itdb_Track *t = find_track(h, dbid);
    if (!t || !itdb_track_has_thumbnails(t)) {
        return 0;
    }
    GdkPixbuf *p = itdb_artwork_get_pixbuf(h->itdb->device, t->artwork, size, size);
    if (!p) {
        return 0;
    }
    *width = gdk_pixbuf_get_width(p);
    *height = gdk_pixbuf_get_height(p);
    const guchar *pixels = gdk_pixbuf_get_pixels(p);
    const int stride = gdk_pixbuf_get_rowstride(p);
    const int channels = gdk_pixbuf_get_n_channels(p);
    const int x = *width / 2;
    memcpy(top, pixels + (*height / 4) * stride + x * channels, 3);
    memcpy(bottom, pixels + (*height * 3 / 4) * stride + x * channels, 3);
    g_object_unref(p);
    return 1;
}
