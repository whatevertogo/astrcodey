//! 宿主统一向沙箱插件 Webview 下发的主题样式表与通信桥接脚本。

use axum::{
    body::Body,
    http::{Response, StatusCode, header},
};

const ASTRCODE_UI_CSS: &[u8] = include_bytes!("../../../assets/ui-kit/astrcode-ui.css");
const ASTRCODE_BRIDGE_JS: &[u8] = include_bytes!("../../../assets/ui-kit/astrcode-bridge.js");

pub(in crate::http) async fn serve_css() -> Response<Body> {
    asset_response("text/css; charset=utf-8", ASTRCODE_UI_CSS)
}

pub(in crate::http) async fn serve_bridge_js() -> Response<Body> {
    asset_response("application/javascript; charset=utf-8", ASTRCODE_BRIDGE_JS)
}

fn asset_response(content_type: &'static str, bytes: &'static [u8]) -> Response<Body> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}
