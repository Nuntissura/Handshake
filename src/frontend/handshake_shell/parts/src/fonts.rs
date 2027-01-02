//! The fonts of the window: those that come with Windows, in the order they are tried.

use std::path::PathBuf;

use kumihimo_text::{FaceRole, FontFace, FontText};
use kumihimo_ui::text::Text;

const FACES: [(&str, &str, u16, FaceRole, &str); 9] = [
    ("Segoe UI", "segoeui.ttf", 400, FaceRole::Text, ""),
    ("Segoe UI", "seguisb.ttf", 600, FaceRole::Text, ""),
    ("Consolas", "consola.ttf", 400, FaceRole::Code, ""),
    ("Consolas", "consolab.ttf", 700, FaceRole::Code, ""),
    ("Yu Gothic", "YuGothR.ttc", 400, FaceRole::Text, "ja"),
    ("Microsoft YaHei", "msyh.ttc", 400, FaceRole::Text, "zh"),
    ("Malgun Gothic", "malgun.ttf", 400, FaceRole::Text, "ko"),
    ("Segoe UI Symbol", "seguisym.ttf", 400, FaceRole::Text, ""),
    ("Segoe UI Emoji", "seguiemj.ttf", 400, FaceRole::Emoji, ""),
];

/// A font that is not installed is left out; without any the window cannot show text.
pub(crate) fn text() -> Result<Text, &'static str> {
    let folder = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:/Windows".into())).join("Fonts");
    let mut engine = FontText::new();
    let mut faces = 0;
    for (family, file, weight, role, languages) in FACES {
        let Ok(bytes) = std::fs::read(folder.join(file)) else {
            continue;
        };
        let languages = languages.split_whitespace().map(str::to_owned).collect();
        let face = FontFace { family: family.to_owned(), weight, role, languages, bytes, index: 0 };
        faces += u32::from(engine.add_face(face).is_ok());
    }
    if faces == 0 {
        return Err("fonts.none_readable");
    }
    Ok(Text::new(Box::new(engine)))
}
