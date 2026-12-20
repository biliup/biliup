use super::types::{VodError, VodResult};
use std::path::Path;

/// Pure-Rust ISO-BMFF (MP4/fMP4) two-track muxer (video + audio -> single `.mp4`).
pub fn mux_isobmff_tracks(_video_path: &Path, _audio_path: &Path, _output_path: &Path) -> VodResult<()> {
    Err(VodError::Mux("muxer not implemented yet".into()))
}
