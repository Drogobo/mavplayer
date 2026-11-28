//! The file types each open dialog offers. The first one is selected; every
//! list ends with "All files", so anything can still be picked.
use crate::engine::SUB_EXTS;
use crate::playlist::{AUDIO_EXTS, PLAYLIST_EXTS, VIDEO_EXTS};
use gpui::PathFilter;

/// Disc images and DVD folders' index file (the disc picker finds the disc
/// around a `VIDEO_TS.IFO`).
const DISC_EXTS: &[&str] = &["iso", "img", "cue", "ifo"];

fn filter(name: &str, extensions: &[&[&'static str]], mime_types: &[&'static str]) -> PathFilter {
    PathFilter {
        name: name.to_string().into(),
        extensions: extensions.iter().flat_map(|list| list.iter()).map(|e| (*e).into()).collect(),
        mime_types: mime_types.iter().map(|m| (*m).into()).collect(),
    }
}

fn all_files() -> PathFilter {
    filter("All files", &[], &[])
}

/// Open, Add files: anything MavPlayer plays.
pub fn media() -> Vec<PathFilter> {
    vec![
        filter("Media files", &[VIDEO_EXTS, AUDIO_EXTS, PLAYLIST_EXTS, &["iso", "cue"]], &["video/*", "audio/*"]),
        filter("Video files", &[VIDEO_EXTS], &["video/*"]),
        filter("Audio files", &[AUDIO_EXTS], &["audio/*"]),
        filter("Playlists", &[PLAYLIST_EXTS], &[]),
        filter("Disc images", &[&["iso", "cue"]], &[]),
        all_files(),
    ]
}

/// Open playlist file.
pub fn playlists() -> Vec<PathFilter> {
    vec![filter("Playlists", &[PLAYLIST_EXTS], &[]), all_files()]
}

/// Load subtitles.
pub fn subtitles() -> Vec<PathFilter> {
    vec![filter("Subtitles", &[SUB_EXTS], &[]), all_files()]
}

/// Upscaling → custom shader.
pub fn shaders() -> Vec<PathFilter> {
    vec![filter("mpv shaders", &[&["glsl", "hook"]], &[]), all_files()]
}

/// Play Disc → a disc image, or a file of a DVD folder.
pub fn discs() -> Vec<PathFilter> {
    vec![filter("Disc images and DVD files", &[DISC_EXTS], &[]), all_files()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_list_offers_all_files_last_and_lists_extensions_without_dots() {
        for list in [media(), playlists(), subtitles(), shaders(), discs()] {
            let last = list.last().unwrap();
            assert!(last.extensions.is_empty() && last.mime_types.is_empty());
            for f in &list {
                assert!(f.extensions.iter().all(|e| !e.starts_with('.') && !e.is_empty()));
            }
        }
        assert!(media()[0].extensions.iter().any(|e| e.as_ref() == "mkv"));
        assert!(media()[0].extensions.iter().any(|e| e.as_ref() == "m3u"));
    }
}
