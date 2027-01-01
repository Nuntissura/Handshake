//! AC213-5: writing of the world with Windows' own fonts. The expected values are written down from the Unicode rules:
//! UAX#29 for characters and words (a picture is no word: a step by word passes over it), UAX#9 for the order on screen.

use kumihimo_text::edit::{deletion, move_caret, Selection, Unit};
use kumihimo_ui::geom::Point;
use kumihimo_ui::paragraph::{Caret, Paragraph, ParagraphRequest, RunStyle};
use kumihimo_ui::text::Text;

use crate::{check, page};

/// A text as its characters, `|` between them; its words; and, when it is not read from left to right throughout, its
/// characters from left to right on the screen.
struct Case(&'static str, &'static str, &'static str, Option<&'static str>);

const CASES: &[Case] = &[
    Case("Japanese", "日|本|語|テ|キ|ス|ト|。", "日|本|語|テキスト|。", None),
    Case("Chinese", "中|文|你|好|！", "中|文|你|好|！", None),
    Case("Korean", "한|국|어| |텍|스|트", "한국어|텍스트", None),
    Case("Korean from parts", "\u{1112}\u{1161}\u{11AB}|국", "\u{1112}\u{1161}\u{11AB}국", None),
    Case("Arabic", "م|ر|ح|ب|ا| |ب|ك", "مرحبا|بك", Some("ك|ب| |ا|ب|ح|ر|م")),
    Case("Arabic with marks", "سَّ|ل|ا|م", "سَّلام", Some("م|ا|ل|سَّ")),
    Case("Hebrew", "ש|ל|ו|ם| |ע|ו|ל|ם", "שלום|עולם", Some("ם|ל|ו|ע| |ם|ו|ל|ש")),
    Case("Hebrew with marks", "ש\u{5C1}\u{5B8}|ל", "ש\u{5C1}\u{5B8}ל", Some("ל|ש\u{5C1}\u{5B8}")),
    Case("Latin with Hebrew", "a|b|c| |ש|ל|ו|ם| |d|e|f", "abc|שלום|def", Some("a|b|c| |ם|ו|ל|ש| |d|e|f")),
    Case(
        "Hebrew with Latin and a number",
        "ש|ל|ו|ם| |a|b|c| |1|2|3| |ע|ו|ל|ם",
        "שלום|abc|123|עולם",
        Some("ם|ל|ו|ע| |a|b|c| |1|2|3| |ם|ו|ל|ש"),
    ),
    Case("combining marks", "e\u{301}|a\u{308}| |o\u{302}", "e\u{301}a\u{308}|o\u{302}", None),
    Case("emoji", "😀|👍| |👨\u{200D}👩\u{200D}👧| |❤\u{FE0F}", "😀👍 👨\u{200D}👩\u{200D}👧 ❤\u{FE0F}", None),
    Case("flags", "🇪🇸|🇫🇷", "🇪🇸🇫🇷", None),
];

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.05
}

fn lay(text: &mut Text, words: &str) -> std::sync::Arc<Paragraph> {
    let style = RunStyle { size: 16.0, weight: 400, mono: false, tnum: false };
    text.paragraph(&ParagraphRequest::new(words, style, 22.0)).expect("a paragraph")
}

/// What is not as the rules say, for one text.
fn wrong(engine: &mut Text, Case(_, characters, words, shown): &Case) -> Vec<String> {
    let (text, mut wrong) = (characters.replace('|', ""), Vec::new());
    let mut same = |what: &str, got: String, wanted: String| {
        if got != wanted {
            wrong.push(format!("{what}: {got}, not {wanted}"));
        }
    };
    let p = lay(engine, &text);
    same("missing glyphs", p.missing_count.to_string(), "0".into());
    same("lines", p.lines.len().to_string(), "1".into());
    let line = &p.lines[0];
    let on_screen: Vec<&str> = line.cells.iter().map(|cell| &text[cell.range.clone()]).collect();
    same("on screen", on_screen.join("|"), shown.unwrap_or(characters).into());
    let selected: f32 = p.selection(0..text.len()).iter().map(|r| r.w()).sum();
    same("all selected", near(selected, line.cells.iter().map(|c| c.x1 - c.x0).sum()).to_string(), "true".into());
    for cell in &line.cells {
        let alone = p.selection(cell.range.clone());
        let covered = alone.len() == 1 && near(alone[0].x0, cell.x0) && near(alone[0].x1, cell.x1);
        same(&format!("selected {:?}", cell.range), format!("{covered} {alone:?}"), format!("true {alone:?}"));
        for (part, edge, offset) in [
            (0.25, cell.x0, if cell.rtl { cell.range.end } else { cell.range.start }),
            (0.75, cell.x1, if cell.rtl { cell.range.start } else { cell.range.end }),
        ] {
            let at = Point::new(cell.x0 + (cell.x1 - cell.x0) * part, line.top + line.height / 2.0);
            let hit = p.hit(at).map(|hit| hit.caret);
            let place = hit.and_then(|caret| p.caret(caret));
            let good = hit.is_some_and(|c| c.offset == offset) && place.is_some_and(|place| near(place.x, edge));
            same(&format!("a click in {:?} at {part}", cell.range), format!("{good} {hit:?} {place:?}"), format!("true {hit:?} {place:?}"));
        }
    }
    let mut at = 0;
    for character in characters.split('|') {
        let (from, to) = (Selection::caret(at), at + character.len());
        same("a step", format!("{:?}", move_caret(&text, from, Unit::Character, true, false)), format!("{:?}", Ok::<_, ()>(Selection::caret(to))));
        same("a step back", format!("{:?}", move_caret(&text, Selection::caret(to), Unit::Character, false, false)), format!("{:?}", Ok::<_, ()>(from)));
        same("delete", format!("{:?}", deletion(&text, from, Unit::Character, true)), format!("{:?}", Ok::<_, ()>(at..to)));
        same("backspace", format!("{:?}", deletion(&text, Selection::caret(to), Unit::Character, false)), format!("{:?}", Ok::<_, ()>(at..to)));
        let stops: Vec<usize> = (at..to).filter(|i| text.is_char_boundary(*i) && p.caret(Caret::before(*i)).is_some()).collect();
        same("caret stops", format!("{stops:?}"), format!("{:?}", [at]));
        at = to;
    }
    let (mut caret, mut steps) = (Selection::caret(0), Vec::new());
    while caret.focus < text.len() && steps.len() < 50 {
        let from = caret.focus;
        caret = move_caret(&text, caret, Unit::Word, true, false).expect("a word");
        steps.push(text[from..caret.focus].trim());
    }
    steps.retain(|step| !step.is_empty());
    same("words", steps.join("|"), (*words).into());
    wrong
}

/// Every text of the corpus, for a document that shows them.
pub fn lines() -> String {
    CASES.iter().map(|case| case.1.replace('|', "")).collect::<Vec<_>>().join("\n")
}

/// A character of the private use area: no font has it.
pub fn missing_line() -> &'static str {
    "\u{10F0A5}"
}

pub fn run(fonts: &page::Fonts) {
    let text = &mut *fonts.borrow_mut();
    for case in CASES {
        let wrong = wrong(text, case);
        let numbers = if wrong.is_empty() { format!("{} characters", case.1.split('|').count()) } else { wrong.join("; ") };
        check(5, wrong.is_empty(), case.0, numbers);
    }
    // From "c" to the second Hebrew letter: one piece of text, two places on the screen.
    let p = lay(text, "abc שלום def");
    let (rects, cells) = (p.selection(2..8), &p.lines[0].cells);
    let good = rects.len() == 2
        && near(rects[0].x0, cells[2].x0) && near(rects[0].x1, cells[3].x1)
        && near(rects[1].x0, cells[6].x0) && near(rects[1].x1, cells[7].x1);
    check(5, good, "a selection across two directions has two rectangles", format!("{rects:?}"));
    let p = lay(text, missing_line());
    let seen = text.shape_diagnostics();
    let good = p.missing_count == 1 && seen.missing_glyphs > 0 && p.lines[0].cells[0].x1 > p.lines[0].cells[0].x0;
    check(5, good, "a missing character is reported", format!("{:?} {seen:?}", p.missing));
}
