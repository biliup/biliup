use super::types::{VodDownloadOptions, VodDownloadResult, VodError, VodFormat, VodResult};
use reqwest::Client;

/// Downloads a selected `VodFormat` (Progressive, DASH with in-process muxing, or HLS) to `options.output_path`.
pub async fn download_format(
    _client: &Client,
    _format: &VodFormat,
    _options: VodDownloadOptions,
) -> VodResult<VodDownloadResult> {
    Err(VodError::custom("download engine not implemented yet"))
}
