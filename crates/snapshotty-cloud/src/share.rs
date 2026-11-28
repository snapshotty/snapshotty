use std::path::Path;

/// Link formatting styles supported by [`CloudShareService`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudLinkFormat {
    Url,
    Markdown,
    Html,
    Bbcode,
    Custom(String),
}

/// Link formatting helpers for shared cloud uploads.
pub struct CloudShareService;

impl CloudShareService {
    /// Format an uploaded file URL according to `style`.
    ///
    /// - `Url`: raw `url`
    /// - `Markdown`: `![alt](target)` for images, `[alt](target)` for videos, escaping `[` and `]`
    ///   in alt text and wrapping URLs containing spaces or parentheses in `<...>`.
    /// - `Html`: `<img src="{escaped_url}" alt="{escaped_basename}">`
    /// - `Bbcode`: `[img]{url}[/img]`
    /// - `Custom(tpl)`: replaces `{link}`, `{file.name}`, `{file.basename}`, `{file.ext}`, `{filename}`.
    pub fn format_link(style: &CloudLinkFormat, url: &str, file_name: &str) -> String {
        let is_image = !Self::is_video_filename(file_name);
        Self::format_link_with_media_kind(style, url, file_name, is_image)
    }

    pub fn format_link_with_media_kind(
        style: &CloudLinkFormat,
        url: &str,
        file_name: &str,
        is_image: bool,
    ) -> String {
        let path = Path::new(file_name);
        let base_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(file_name);
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        let last_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(file_name);

        match style {
            CloudLinkFormat::Url => url.to_string(),
            CloudLinkFormat::Markdown => {
                let alt = base_name.replace('[', "\\[").replace(']', "\\]");
                let needs_angles = url.contains(' ') || url.contains('(') || url.contains(')');
                let target = if needs_angles {
                    format!("<{url}>")
                } else {
                    url.to_string()
                };
                if is_image {
                    format!("![{alt}]({target})")
                } else {
                    format!("[{alt}]({target})")
                }
            }
            CloudLinkFormat::Html => {
                let escaped_url = Self::escape_html(url);
                let escaped_alt = Self::escape_html(base_name);
                format!("<img src=\"{escaped_url}\" alt=\"{escaped_alt}\">")
            }
            CloudLinkFormat::Bbcode => format!("[img]{url}[/img]"),
            CloudLinkFormat::Custom(template) => template
                .replace("{link}", url)
                .replace("{file.name}", last_name)
                .replace("{filename}", last_name)
                .replace("{file.basename}", base_name)
                .replace("{file.ext}", ext),
        }
    }

    pub fn is_video_filename(file_name: &str) -> bool {
        let ext = Path::new(file_name)
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase());
        matches!(
            ext.as_deref(),
            Some("mov" | "mp4" | "webm" | "mkv" | "avi" | "m4v")
        )
    }

    pub fn escape_html(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&#39;")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_link_variants() {
        let url = "https://cdn.example.com/snapshotty/shot.png";
        assert_eq!(
            CloudShareService::format_link(&CloudLinkFormat::Url, url, "shot.png"),
            url
        );
        assert_eq!(
            CloudShareService::format_link(
                &CloudLinkFormat::Markdown,
                "https://cdn.example.com/my (1).png",
                "Screen [Shot].png"
            ),
            r"![Screen \[Shot\]](<https://cdn.example.com/my (1).png>)"
        );
        assert_eq!(
            CloudShareService::format_link(
                &CloudLinkFormat::Markdown,
                "https://cdn.example.com/clip.mp4",
                "clip.mp4"
            ),
            "[clip](https://cdn.example.com/clip.mp4)"
        );
        assert_eq!(
            CloudShareService::format_link(
                &CloudLinkFormat::Html,
                "https://cdn.example.com/a&b.png",
                "a\"b.png"
            ),
            "<img src=\"https://cdn.example.com/a&amp;b.png\" alt=\"a&quot;b\">"
        );
        assert_eq!(
            CloudShareService::format_link(&CloudLinkFormat::Bbcode, url, "shot.png"),
            "[img]https://cdn.example.com/snapshotty/shot.png[/img]"
        );
        assert_eq!(
            CloudShareService::format_link(
                &CloudLinkFormat::Custom("[{file.basename}.{file.ext}]({link})".to_string()),
                url,
                "shot.png"
            ),
            "[shot.png](https://cdn.example.com/snapshotty/shot.png)"
        );
    }
}
