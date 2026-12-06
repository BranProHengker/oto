use std::collections::HashMap;

use deunicode::deunicode_char;
use pinyin::ToPinyin as _;

use super::japanese::Readings;
use crate::{Lyrics, LyricsHit, LyricsLine, RomanizedText, WritingSystem};

/// The writing systems whose lyrics are given a romanization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scripts(u8);

impl Scripts {
    /// Every writing system.
    pub const ALL: Self = Self((1 << WritingSystem::ALL.len()) - 1);
    /// No writing system, for a listener who reads no romanization.
    pub const NONE: Self = Self(0);

    pub fn contains(self, system: WritingSystem) -> bool {
        self.0 & bit(system) != 0
    }

    /// Whether every writing system of `other` is in this set too.
    pub fn covers(self, other: Self) -> bool {
        other.0 & !self.0 == 0
    }
}

impl FromIterator<WritingSystem> for Scripts {
    fn from_iter<I: IntoIterator<Item = WritingSystem>>(systems: I) -> Self {
        Self(systems.into_iter().fold(0, |set, system| set | bit(system)))
    }
}

/// Romanizes lyrics in the selected scripts. Reuse one instance across a track's sheets to
/// share readings of repeated lines.
pub struct Romanizer {
    scripts: Scripts,
    /// The romanization of every line converted so far, by writing system.
    lines: [HashMap<String, Option<RomanizedText>>; WritingSystem::ALL.len()],
    readings: Readings,
}

impl Romanizer {
    pub fn new(scripts: Scripts) -> Self {
        Self {
            scripts,
            lines: Default::default(),
            readings: Readings::default(),
        }
    }

    /// Romanizes the sheet of every hit, as [`Self::sheet`] does.
    pub fn hits(&mut self, hits: &mut [LyricsHit]) {
        for hit in hits {
            self.sheet(&mut hit.lyrics);
        }
    }

    /// Romanizes an unconverted sheet when its writing system is enabled. Detects the script
    /// from the whole sheet so kanji-only lines in a Japanese song use Japanese readings.
    pub fn sheet(&mut self, lyrics: &mut Lyrics) {
        match lyrics {
            Lyrics::Plain { text, romanized } => {
                if romanized.is_none() {
                    *romanized = self.plain(text);
                }
            }
            Lyrics::Synced { lines } => {
                if lines.iter().any(romanized_complete) {
                    return;
                }
                let Some(system) = self.wanted(texts(&lines[..])) else {
                    return;
                };
                let mut fresh = lines.to_vec();
                let mut gained = false;
                for line in &mut fresh {
                    if let Some(romanized) = line.romanized.as_mut() {
                        if romanized.writing_system == WritingSystem::Other {
                            romanized.writing_system = system;
                            gained = true;
                        }
                        if romanized.tokens.is_empty()
                            && let Some(generated) = self.line(&line.text, system)
                        {
                            romanized.tokens = generated.tokens;
                            gained = true;
                        }
                    } else {
                        line.romanized = self.line(&line.text, system);
                        gained |= line.romanized.is_some();
                    }
                    for lane in &mut line.secondary {
                        if let Some(romanized) = lane.romanized.as_mut() {
                            if romanized.writing_system == WritingSystem::Other {
                                romanized.writing_system = system;
                                gained = true;
                            }
                            if romanized.tokens.is_empty()
                                && let Some(generated) = self.line(&lane.text, system)
                            {
                                romanized.tokens = generated.tokens;
                                gained = true;
                            }
                        } else {
                            lane.romanized = self.line(&lane.text, system);
                            gained |= lane.romanized.is_some();
                        }
                    }
                }
                // a sheet that gains nothing keeps its lines, so it still reads as unchanged
                if gained {
                    *lines = fresh.into();
                }
            }
        }
    }

    /// The romanization of unsynced lyrics, converted line by line so its text holds exactly one
    /// line for each line of `text`. A line that needs no romanization is left blank.
    pub fn plain(&mut self, text: &str) -> Option<RomanizedText> {
        let system = self.wanted(std::iter::once(text))?;
        let lines = text
            .lines()
            .map(|line| self.line(line, system).map(|romanized| romanized.text))
            .collect::<Vec<_>>();
        lines.iter().any(Option::is_some).then(|| RomanizedText {
            text: lines
                .into_iter()
                .map(Option::unwrap_or_default)
                .collect::<Vec<_>>()
                .join("\n"),
            writing_system: system,
            tokens: Vec::new(),
        })
    }

    /// The writing system of a sheet's texts, when it is one of the scripts.
    fn wanted<'a>(&self, texts: impl Iterator<Item = &'a str>) -> Option<WritingSystem> {
        detect(texts).filter(|system| self.scripts.contains(*system))
    }

    fn line(&mut self, text: &str, system: WritingSystem) -> Option<RomanizedText> {
        if !text.chars().any(non_latin_letter) {
            return None;
        }
        let held = &self.lines[system_index(system)];
        if let Some(romanized) = held.get(text) {
            return romanized.clone();
        }
        let romanized = convert(text, system, &mut self.readings);
        self.lines[system_index(system)].insert(text.to_owned(), romanized.clone());
        romanized
    }
}

/// The romanization of unsynced lyrics, converted line by line so its text holds exactly one line
/// for each line of `text`. A line that needs no romanization is left blank.
pub fn plain(text: &str) -> Option<RomanizedText> {
    Romanizer::new(Scripts::ALL).plain(text)
}

pub fn romanize_batch(texts: &[&str]) -> Vec<Option<String>> {
    let mut romanizer = Romanizer::new(Scripts::ALL);
    let Some(system) = romanizer.wanted(texts.iter().copied()) else {
        return texts
            .iter()
            .map(|t| romanizer.plain(t).map(|r| r.text))
            .collect();
    };
    texts
        .iter()
        .map(|t| romanizer.line(t, system).map(|r| r.text))
        .collect()
}

fn romanized_complete(line: &LyricsLine) -> bool {
    let done = |romanized: Option<&RomanizedText>| {
        romanized.is_some_and(|r| r.writing_system != WritingSystem::Other)
    };
    done(line.romanized.as_ref())
        || line
            .secondary
            .iter()
            .any(|lane| done(lane.romanized.as_ref()))
}

fn texts(lines: &[LyricsLine]) -> impl Iterator<Item = &str> {
    lines.iter().flat_map(|line| {
        std::iter::once(line.text.as_str())
            .chain(line.secondary.iter().map(|lane| lane.text.as_str()))
    })
}

/// The writing system of a song: Japanese once any kana turns up, else the script most of its
/// non-Latin letters are in.
fn detect<'a>(texts: impl Iterator<Item = &'a str>) -> Option<WritingSystem> {
    let mut counts = [0usize; WritingSystem::ALL.len()];
    for letter in texts.flat_map(str::chars) {
        if super::japanese::kana(letter) {
            return Some(WritingSystem::Japanese);
        }
        if non_latin_letter(letter) {
            counts[system_index(system_of(letter))] += 1;
        }
    }
    counts
        .into_iter()
        .enumerate()
        .filter(|(_, count)| *count > 0)
        .max_by_key(|(_, count)| *count)
        .map(|(index, _)| WritingSystem::ALL[index])
}

/// Leaves lines without non-Latin letters untouched, regardless of the song's writing system.
fn convert(text: &str, system: WritingSystem, readings: &mut Readings) -> Option<RomanizedText> {
    if !text.chars().any(non_latin_letter) {
        return None;
    }
    let (romanized, tokens) = match system {
        WritingSystem::Japanese => {
            let tokens = super::japanese::ruby_tokens(text, readings);
            let romanized = super::japanese::romanize(text, readings);
            (romanized, tokens)
        }
        WritingSystem::Chinese => {
            let romanized = chinese(text);
            let tokens = chinese_ruby_tokens(text);
            (romanized, tokens)
        }
        _ => {
            let romanized = universal(text);
            (romanized, Vec::new())
        }
    };
    let romanized = tidy(&romanized);
    (!romanized.is_empty() && romanized != tidy(text)).then_some(RomanizedText {
        text: romanized,
        writing_system: system,
        tokens,
    })
}

fn chinese_ruby_tokens(text: &str) -> Vec<(String, String)> {
    let mut tokens = Vec::new();
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !tokens.last().is_some_and(|(s, _)| s == " ") {
                tokens.push((" ".to_string(), String::new()));
            }
        } else if let Some(syllable) = ch.to_pinyin() {
            tokens.push((ch.to_string(), syllable.with_tone().to_string()));
        } else if is_full_width_punctuation(ch) {
            tokens.push((ch.to_string(), String::new()));
        } else if let Some(pinyin) = deunicode_char(ch) {
            tokens.push((ch.to_string(), pinyin.to_string()));
        } else {
            tokens.push((ch.to_string(), String::new()));
        }
    }
    tokens
}

fn system_of(letter: char) -> WritingSystem {
    match letter as u32 {
        0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x323af => {
            WritingSystem::Chinese
        }
        0x1100..=0x11ff | 0x3130..=0x318f | 0xa960..=0xa97f | 0xac00..=0xd7af | 0xd7b0..=0xd7ff => {
            WritingSystem::Korean
        }
        0x0400..=0x052f | 0x1c80..=0x1c8f | 0x2de0..=0x2dff | 0xa640..=0xa69f => {
            WritingSystem::Cyrillic
        }
        0x0370..=0x03ff | 0x1f00..=0x1fff => WritingSystem::Greek,
        0x0600..=0x06ff | 0x0750..=0x077f | 0x08a0..=0x08ff | 0xfb50..=0xfdff | 0xfe70..=0xfeff => {
            WritingSystem::Arabic
        }
        _ => WritingSystem::Other,
    }
}

const fn bit(system: WritingSystem) -> u8 {
    1 << system_index(system)
}

const fn system_index(system: WritingSystem) -> usize {
    match system {
        WritingSystem::Japanese => 0,
        WritingSystem::Chinese => 1,
        WritingSystem::Korean => 2,
        WritingSystem::Cyrillic => 3,
        WritingSystem::Greek => 4,
        WritingSystem::Arabic => 5,
        WritingSystem::Other => 6,
    }
}

/// Marks that open a group, so the word after them follows without a space. Straight quotes are
/// included since they open as often as they close.
const HUGS_NEXT: &str = "([{<\"'“‘";

/// Marks that open a group and so take a space before them after a word.
const OPENS: &str = "([{<“‘";

/// Writes Han characters as lowercase pinyin with tone marks, one spaced syllable each, and
/// full-width punctuation as its ASCII form so it hugs the syllable before it.
fn chinese(text: &str) -> String {
    let mut romanized = String::new();
    let mut after_break = false;
    for letter in text.chars() {
        if let Some(syllable) = letter.to_pinyin() {
            if romanized
                .chars()
                .next_back()
                .is_some_and(|last| !last.is_whitespace() && !HUGS_NEXT.contains(last))
            {
                romanized.push(' ');
            }
            romanized.push_str(syllable.with_tone());
            after_break = true;
            continue;
        }
        let punctuation = is_full_width_punctuation(letter) && !letter.is_whitespace();
        let mut buffer = [0; 4];
        let written = match (punctuation, non_latin_letter(letter)) {
            (true, _) => deunicode_char(letter).unwrap_or("").trim(),
            (false, true) => deunicode_char(letter).unwrap_or(""),
            (false, false) => letter.encode_utf8(&mut buffer),
        };
        if after_break
            && written
                .chars()
                .next()
                .is_some_and(|first| first.is_alphanumeric() || OPENS.contains(first))
        {
            romanized.push(' ');
        }
        after_break = (punctuation || letter == '”' || (after_break && letter == '’'))
            && written
                .chars()
                .next_back()
                .is_some_and(|last| !HUGS_NEXT.contains(last));
        romanized.push_str(written);
    }
    romanized
}

fn is_full_width_punctuation(letter: char) -> bool {
    matches!(
        letter as u32,
        0x3000..=0x303f | 0xff01..=0xff0f | 0xff1a..=0xff20 | 0xff3b..=0xff40 | 0xff5b..=0xff65
    )
}

fn universal(text: &str) -> String {
    let mut romanized = String::new();
    for letter in text.chars() {
        match non_latin_letter(letter) {
            true => romanized.push_str(deunicode_char(letter).unwrap_or("")),
            false => romanized.push(letter),
        }
    }
    romanized
}

fn non_latin_letter(letter: char) -> bool {
    letter.is_alphabetic() && !latin(letter)
}

fn latin(letter: char) -> bool {
    matches!(
        letter as u32,
        0x0041..=0x024f | 0x1d00..=0x1eff | 0x2c60..=0x2c7f | 0xa720..=0xa7ff | 0xab30..=0xab6f
    )
}

fn tidy(text: &str) -> String {
    text.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::{LyricsLane, Voice};

    use super::*;

    #[test]
    fn romanizes_japanese_with_song_wide_script_detection() {
        let system = detect(["こんにちは世界", "君のそばにいるよ"].into_iter())
            .expect("kana identifies Japanese");

        assert_eq!(
            convert("こんにちは世界", system, &mut Readings::default())
                .as_ref()
                .map(|text| text.text.as_str()),
            Some("konnichiwa sekai")
        );
    }

    #[test]
    fn generates_primary_and_background_romanization() {
        let lines = vec![LyricsLine {
            start: Duration::ZERO,
            end: None,
            text: "Привет".to_owned(),
            romanized: None,
            words: None,
            secondary: vec![LyricsLane {
                start: Duration::ZERO,
                end: None,
                text: "мир".to_owned(),
                romanized: None,
                words: None,
            }],
            voice: Voice::Lead,
        }];
        let mut lyrics = Lyrics::Synced {
            lines: lines.into(),
        };

        Romanizer::new(Scripts::ALL).sheet(&mut lyrics);

        let Lyrics::Synced { lines } = &lyrics else {
            unreachable!()
        };

        assert_eq!(
            lines[0].romanized.as_ref().map(|text| text.text.as_str()),
            Some("Privet")
        );
        assert_eq!(
            lines[0].secondary[0]
                .romanized
                .as_ref()
                .map(|text| text.text.as_str()),
            Some("mir")
        );
        assert_eq!(
            lines[0].romanized.as_ref().map(|text| text.writing_system),
            Some(WritingSystem::Cyrillic)
        );
    }

    #[test]
    fn romanizes_cyrillic_locally() {
        let romanized = plain("Привет, мир!").expect("Cyrillic is romanized");
        assert_eq!(romanized.text, "Privet, mir!");
        assert_eq!(romanized.writing_system, WritingSystem::Cyrillic);
    }

    #[test]
    fn distinguishes_selectable_writing_systems() {
        let cases = [
            ("你好", WritingSystem::Chinese),
            ("안녕하세요", WritingSystem::Korean),
            ("Γειά", WritingSystem::Greek),
            ("مرحبا", WritingSystem::Arabic),
            ("שלום", WritingSystem::Other),
        ];

        for (text, expected) in cases {
            assert_eq!(detect(std::iter::once(text)), Some(expected));
        }
    }

    #[test]
    fn latin_lyrics_do_not_get_a_duplicate_line() {
        assert_eq!(plain("Déjà vu"), None);
    }
}
