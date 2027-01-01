//! Cuts the output of a shell at the sequences this crate has to know about before the emulation does.
//!
//! Strings that the emulation does not use stay out of it, because it writes unknown ones to its debug log, and they
//! can hold command lines.

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
/// These two end any sequence at once.
const CANCEL: [u8; 2] = [0x18, 0x1a];
/// Longest string kept. Longer ones are pictures and the like, which are not shown.
const LONGEST_TEXT: usize = 1024 * 1024;
const LONGEST_SEQUENCE: usize = 256;

pub enum Piece<'a> {
    Bytes(&'a [u8]),
    /// An operating system command, without its start and end.
    Text(&'a [u8]),
    /// To or from the second screen of full-screen programs.
    Alternate(&'a [u8]),
    ClearHistory(&'a [u8]),
    Reset(&'a [u8]),
    PushTitle,
    PopTitle,
}

#[derive(Default)]
enum State {
    #[default]
    Ground,
    Escape,
    Sequence,
    Text,
    TextEscape,
    Skip,
    SkipEscape,
}

#[derive(Default)]
pub struct Scanner {
    state: State,
    held: Vec<u8>,
    too_long: bool,
}

impl Scanner {
    /// Gives `bytes` in order, in pieces.
    pub fn scan(&mut self, bytes: &[u8], mut take: impl FnMut(Piece<'_>)) {
        // Start of the plain output not yet given.
        let mut from = 0;
        for (at, &byte) in bytes.iter().enumerate() {
            match self.state {
                State::Ground => {
                    if byte == ESC {
                        if from < at {
                            take(Piece::Bytes(&bytes[from..at]));
                        }
                        self.escape();
                    }
                    continue;
                }
                State::Escape => self.after_escape(byte, &mut take),
                State::Sequence => match byte {
                    ESC => {
                        take(Piece::Bytes(&self.held));
                        self.escape();
                    }
                    0x40..=0x7e => {
                        self.held.push(byte);
                        take(sequence(&self.held));
                        self.state = State::Ground;
                    }
                    _ => {
                        self.held.push(byte);
                        if CANCEL.contains(&byte) || self.held.len() > LONGEST_SEQUENCE {
                            take(Piece::Bytes(&self.held));
                            self.state = State::Ground;
                        }
                    }
                },
                State::Text => match byte {
                    BEL => self.end_text(&mut take),
                    ESC => self.state = State::TextEscape,
                    _ if CANCEL.contains(&byte) => self.state = State::Ground,
                    _ if self.held.len() < LONGEST_TEXT => self.held.push(byte),
                    _ => self.too_long = true,
                },
                State::TextEscape => {
                    self.end_text(&mut take);
                    if byte != b'\\' {
                        self.escape();
                        self.after_escape(byte, &mut take);
                    }
                }
                State::Skip => match byte {
                    ESC => self.state = State::SkipEscape,
                    _ if CANCEL.contains(&byte) => self.state = State::Ground,
                    _ => {}
                },
                State::SkipEscape => {
                    self.state = State::Ground;
                    if byte != b'\\' {
                        self.escape();
                        self.after_escape(byte, &mut take);
                    }
                }
            }
            from = at + 1;
        }
        if matches!(self.state, State::Ground) && from < bytes.len() {
            take(Piece::Bytes(&bytes[from..]));
        }
    }

    fn escape(&mut self) {
        self.held.clear();
        self.held.push(ESC);
        self.state = State::Escape;
    }

    fn after_escape(&mut self, byte: u8, take: &mut impl FnMut(Piece<'_>)) {
        self.state = match byte {
            ESC => State::Escape,
            b'[' => {
                self.held.push(byte);
                State::Sequence
            }
            b']' => {
                self.held.clear();
                self.too_long = false;
                State::Text
            }
            b'P' | b'X' | b'^' | b'_' => State::Skip,
            _ => {
                self.held.push(byte);
                take(if byte == b'c' { Piece::Reset(&self.held) } else { Piece::Bytes(&self.held) });
                State::Ground
            }
        };
    }

    fn end_text(&mut self, take: &mut impl FnMut(Piece<'_>)) {
        if !self.too_long {
            take(Piece::Text(&self.held));
        }
        self.state = State::Ground;
    }
}

fn sequence(held: &[u8]) -> Piece<'_> {
    let (inside, last) = (&held[2..held.len() - 1], held[held.len() - 1]);
    let has = |inside: &[u8], wanted: &[&[u8]]| inside.split(|byte| *byte == b';').any(|part| wanted.contains(&part));
    match (inside.first(), last) {
        (Some(b'?'), b'h' | b'l') => {
            let (modes, on) = (&inside[1..], last == b'h');
            if has(modes, &[b"1049"]) {
                Piece::Alternate(held)
            } else if has(modes, &[b"47", b"1047"]) {
                // The older forms, which the emulation does not know.
                Piece::Alternate(if on { b"\x1b[?1049h" } else { b"\x1b[?1049l" })
            } else {
                Piece::Bytes(held)
            }
        }
        (Some(b'3'), b'J') if inside == b"3" => Piece::ClearHistory(held),
        (Some(b'2'), b't') if inside.starts_with(b"22") => Piece::PushTitle,
        (Some(b'2'), b't') if inside.starts_with(b"23") => Piece::PopTitle,
        _ => Piece::Bytes(held),
    }
}
