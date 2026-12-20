use stripchat_recorder_lib::streaming::identity::{CB_PREFIX, normalize};
use tauri::{AppHandle, Manager, Url, WebviewUrl, WebviewWindowBuilder, webview::NewWindowResponse};

#[tauri::command]
pub async fn open_room_webview(
    app: AppHandle,
    username: String,
    chinese: bool,
) -> Result<(), String> {
    let identity = normalize(&username).map_err(|error| error.to_string())?;
    if identity != username {
        return Err("Invalid room identity".into());
    }

    let (platform, domain, address, name) = if let Some(name) = identity.strip_prefix(CB_PREFIX) {
        let host = if chinese { "zh-hans.chaturbate.com" } else { "chaturbate.com" };
        ("chaturbate", "chaturbate.com", format!("https://{host}/{name}/"), name)
    } else {
        let name = identity.as_str();
        ("stripchat", "stripchat.com", format!("https://stripchat.com/{name}"), name)
    };
    let label = format!("room-view-{platform}-{}", name.replace('@', ":"));
    if let Some(window) = app.get_webview_window(&label) {
        window.unminimize().map_err(|error| error.to_string())?;
        window.show().map_err(|error| error.to_string())?;
        return window.set_focus().map_err(|error| error.to_string());
    }

    let url = Url::parse(&address).map_err(|error| error.to_string())?;
    WebviewWindowBuilder::new(&app, label, WebviewUrl::External(url))
        .title(format!("{name} · STR Recorder"))
        .inner_size(1100.0, 720.0)
        .min_inner_size(640.0, 420.0)
        .incognito(false)
        .on_navigation(move |url| {
            // Wry applies this filter to subframes as well. Stripchat's official
            // email sign-in embeds Cloudflare Turnstile.
            let stripchat = domain == "stripchat.com";
            if stripchat && matches!(url.as_str(), "about:blank" | "about:srcdoc") {
                return true;
            }
            url.scheme() == "https"
                && url.port().is_none()
                && url.username().is_empty()
                && url.password().is_none()
                && url.host_str().is_some_and(|host| {
                    host == domain
                        || host.strip_suffix(domain).is_some_and(|prefix| prefix.ends_with('.'))
                        || (stripchat && host == "challenges.cloudflare.com")
                })
        })
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .build()
        .map_err(|error| error.to_string())?;

    Ok(())
}
