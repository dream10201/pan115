//! Presentation helpers shared by the feature views.

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme as _, Icon, WindowExt as _};
use gpui_kit::{
    App, Bounds, Context, Hsla, IntoElement, ParentElement as _, RenderOnce, Styled as _, Window, canvas, div,
    fill, point, size,
};

use crate::actions::SignOut;
use crate::api::{self, Error};
use crate::runtime;

/// Shows `error` to the user; an expired session sends them back to sign-in.
pub fn report(error: &Error, window: &mut Window, cx: &mut App) {
    window.push_notification(Notification::error(error.to_string()), cx);
    if matches!(error, Error::Unauthorized) {
        window.dispatch_action(Box::new(SignOut), cx);
    }
}

/// Runs an API call on the I/O runtime and applies the result to the view,
/// reporting failures. The view may close in the meantime.
pub fn request<V: 'static, T: Send + 'static>(
    window: &mut Window,
    cx: &mut Context<V>,
    work: impl Future<Output = api::Result<T>> + Send + 'static,
    done: impl FnOnce(&mut V, T, &mut Window, &mut Context<V>) + 'static,
) {
    let work = runtime::spawn(work);
    cx.spawn_in(window, async move |this, cx| {
        let result = work.await;
        this.update_in(cx, |view, window, cx| match result {
            Ok(value) => done(view, value, window, cx),
            Err(error) => report(&error, window, cx),
        })
        .ok();
    })
    .detach();
}

pub fn file_icon(name: &str, is_dir: bool, cx: &App) -> Icon {
    let theme = cx.theme();
    if is_dir {
        return Icon::new(IconName::Folder).text_color(theme.yellow);
    }
    let extension = name.rsplit_once('.').map_or(String::new(), |(_, ext)| ext.to_ascii_lowercase());
    let (icon, color) = match extension.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "heic" | "svg" | "tif" | "tiff" => {
            (IconName::FileImage, theme.green)
        }
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "m2ts" | "rmvb" | "webm" | "iso" => {
            (IconName::FileVideoCamera, theme.magenta)
        }
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "m4a" | "ape" | "wma" => (IconName::FileMusic, theme.cyan),
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "zst" => (IconName::FileArchive, theme.red),
        "xls" | "xlsx" | "csv" | "numbers" => (IconName::FileSpreadsheet, theme.green),
        "txt" | "md" | "doc" | "docx" | "pdf" | "ppt" | "pptx" | "rtf" | "pages" => (IconName::FileText, theme.blue),
        "epub" | "mobi" | "azw3" => (IconName::BookOpen, theme.blue),
        "rs" | "py" | "js" | "ts" | "go" | "c" | "cpp" | "h" | "java" | "json" | "html" | "css" | "sh" => {
            (IconName::FileCode, theme.muted_foreground)
        }
        _ => (IconName::File, theme.muted_foreground),
    };
    Icon::new(icon).text_color(color)
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

pub fn local_time(timestamp: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_opt(timestamp, 0).single() {
        Some(time) if timestamp > 0 => time.format("%Y-%m-%d %H:%M").to_string(),
        _ => "—".into(),
    }
}

/// A QR code drawn module by module.
#[derive(IntoElement)]
pub struct QrCode {
    modules: Rc<QrModules>,
}

pub struct QrModules {
    width: usize,
    dark: Vec<bool>,
}

impl QrModules {
    pub fn encode(content: &str) -> Option<Rc<Self>> {
        let code = qrcode::QrCode::new(content.as_bytes()).ok()?;
        let dark = code.to_colors().into_iter().map(|color| color == qrcode::Color::Dark).collect();
        Some(Rc::new(Self { width: code.width(), dark }))
    }
}

impl QrCode {
    pub fn new(modules: Rc<QrModules>) -> Self {
        Self { modules }
    }
}

impl RenderOnce for QrCode {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let (ink, paper): (Hsla, Hsla) = (cx.theme().foreground, cx.theme().background);
        let modules = self.modules;
        div().size_full().child(
            canvas(
                |_, _, _| {},
                move |bounds, (), window, _| {
                    window.paint_quad(fill(bounds, paper));
                    // One module of quiet zone on each side.
                    let cells = modules.width + 2;
                    let cell = (bounds.size.width.min(bounds.size.height) / cells as f32).floor();
                    let side = cell * cells as f32;
                    let origin = bounds.origin
                        + point((bounds.size.width - side) / 2.0 + cell, (bounds.size.height - side) / 2.0 + cell);
                    for (index, _) in modules.dark.iter().enumerate().filter(|(_, dark)| **dark) {
                        let (x, y) = (index % modules.width, index / modules.width);
                        let module = Bounds::new(origin + point(cell * x as f32, cell * y as f32), size(cell, cell));
                        window.paint_quad(fill(module, ink));
                    }
                },
            )
            .size_full(),
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn formats_sizes() {
        assert_eq!(super::human_size(512), "512 B");
        assert_eq!(super::human_size(1536), "1.5 KB");
        assert_eq!(super::human_size(5 << 30), "5.0 GB");
    }

    #[test]
    fn encodes_qr_modules() {
        let modules = super::QrModules::encode("https://115.com").unwrap();
        assert_eq!(modules.dark.len(), modules.width * modules.width);
    }
}
