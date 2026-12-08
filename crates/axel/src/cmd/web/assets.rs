//! The page a web pane shows, built into the binary: no files to install,
//! nothing fetched from anywhere but this pane's own server.

pub const PAGE: &str = include_str!("assets/page.html");
pub const CSS: &str = include_str!("assets/app.css");
pub const JS: &str = include_str!("assets/app.js");

/// The usage dashboard: a page of its own, sharing the server and fonts.
pub const USAGE_PAGE: &str = include_str!("assets/usage.html");
pub const USAGE_CSS: &str = include_str!("assets/usage.css");
pub const USAGE_JS: &str = include_str!("assets/usage.js");

/// The launcher's header: the axolotl and "Why not today?".  No script.
pub const HEADER_PAGE: &str = include_str!("assets/header.html");
pub const HEADER_CSS: &str = include_str!("assets/header.css");

/// Axel's axolotl, 160 px square, for the dashboard's header and favicon.
pub const AXOLOTL_PNG: &[u8] = include_bytes!("assets/axolotl.png");

/// JetBrains Mono 2.304 (SIL OFL 1.1, `assets/fonts/OFL.txt`), the font
/// Rex's terminal draws with by default (Ghostty's built-in one), which
/// Ladybird can only use from here: it isn't installed as a system font.
///
/// Axel Symbols is a six-glyph subset of Adwaita Fonts 51.0's Adwaita Mono
/// Regular (Iosevka 34.8.0, SIL OFL 1.1). See `assets/fonts/AxelSymbols.md`
/// for the pinned source, subsetting and family rename commands.
pub const FONTS: [(&str, &[u8]); 4] = [
    ("/fonts/JetBrainsMono-Regular.woff2", include_bytes!("assets/fonts/JetBrainsMono-Regular.woff2")),
    ("/fonts/JetBrainsMono-Bold.woff2", include_bytes!("assets/fonts/JetBrainsMono-Bold.woff2")),
    ("/fonts/JetBrainsMono-Italic.woff2", include_bytes!("assets/fonts/JetBrainsMono-Italic.woff2")),
    ("/fonts/AxelSymbols-Regular.woff2", include_bytes!("assets/fonts/AxelSymbols-Regular.woff2")),
];

#[cfg(test)]
mod tests {
    /// Every font stack in the page falls back to Axel Symbols, so the
    /// plan-limit glyphs (`▰▱↻`) draw the same wherever they land.
    #[test]
    fn every_font_stack_has_axel_symbols() {
        let stacks: Vec<&str> = super::CSS
            .lines()
            .filter_map(|l| ["font:", "font-family:", "--mono:"].iter().find_map(|k| l.split_once(k)).map(|(_, v)| v))
            .filter(|v| v.contains(','))
            .collect();
        assert!(!stacks.is_empty());
        let missing: Vec<&&str> = stacks.iter().filter(|v| !v.contains("\"Axel Symbols\"")).collect();
        assert!(missing.is_empty(), "font stacks without Axel Symbols: {missing:?}");
    }
}
