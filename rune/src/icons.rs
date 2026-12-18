//! Scalable strokes on the same 16-unit grid as the GPUI controls.
macro_rules! icons {
    ($($name:ident => $path:literal),*) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub enum Icon { $($name),* }

        impl Icon {
            pub fn render(self, size: f32, color: u32) -> rune::El {
                let glyph = match self {
                    $(Self::$name => &rune::Icon {
                        name: stringify!($name),
                        view: 16.,
                        body: concat!(
                            r#"<path fill="none" stroke="currentColor" stroke-width="1.4" "#,
                            r#"stroke-linecap="round" stroke-linejoin="round" d=""#,
                            $path, r#""/>"#
                        ),
                    }),*
                };
                rune::icon(glyph, size).color(rune::Color::srgb(color))
            }
        }
    }
}

icons! {
 Cut => "M6 4a2 2 0 1 1-4 0a2 2 0 1 1 4 0M6 12a2 2 0 1 1-4 0a2 2 0 1 1 4 0M5.5 5.5L14 14M5.5 10.5L14 2",
 FolderOpen => "M2 13V3h5l2 2h4v2M2 13l2-6h11l-2 6Z",
 Edit => "M2 14l1-4 9-9 3 3-9 9Z M10 3l3 3",
 Delete => "M2 4h12M6 4V2h4v2M4 4l1 10h6l1-10M7 7v4M9 7v4",
 ArrowBack => "M14 8H2m6-6L2 8l6 6",
 VolumeUp => "M2 6h2l4-4v12l-4-4H2Z M10 5q3 3 0 6M12 2q6 6 0 12",
 VolumeDown => "M2 6h2l4-4v12l-4-4H2Z M10 5q3 3 0 6",
 VolumeOff => "M2 6h2l4-4v12l-4-4H2Z M10 6l4 4m0-4-4 4",
 Play => "M4 2l10 6-10 6Z",
 Pause => "M5 2v12M11 2v12",
 Close => "M3 3l10 10M13 3L3 13",
 Minimize => "M2 8h12",
 Refresh => "M14 7a6 6 0 1 0-1 5M14 2v5H9",
 Check => "M2 8l4 4 8-9",
 Copy => "M6 6h8v8H6Z M3 10H2V2h8v1",
 Share => "M8 10V1M4 5l4-4 4 4M3 8H2v6h12V8h-1"
}
