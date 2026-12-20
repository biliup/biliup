//! Bilibili Web API modules (WBI signing, search, trending, video
//! understanding, user/social relations, personal library, comments,
//! danmaku, dynamics, messages, and creator analytics).

pub mod analytics;
pub mod comment;
pub mod danmaku_vod;
pub mod dynamic_msg;
pub mod library;
pub mod search;
pub mod user_social;
pub mod video_info;
pub mod wbi;

pub use library::{WriteGate, WriteOutcome, WritePreview};
pub use wbi::{
    BILIBILI_API_BASE, BILIBILI_LIVE_API_BASE, BILIBILI_SUGGEST_BASE, BiliApiClient, BiliApiError,
    BiliApiResult, MIXIN_KEY_ENC_TAB, WbiSigner, create_mixin_key, decode_envelope,
    extract_cookie_value, extract_wbi_key_from_url, has_sessdata, normalize_https_url,
    parse_cookie_header_from_json, parse_cookie_header_from_login_info, sanitize_wbi_value,
    sign_wbi_params,
};
