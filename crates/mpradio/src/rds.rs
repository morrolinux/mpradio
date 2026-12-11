//! RDS text: pattern formatting, character set clean-up and scrolling.

use std::time::{Duration, Instant};

use crate::audio::TrackInfo;

/// Shortest time a PS window stays on air. PiFmAdv sends the whole PS about
/// twice a second, and receivers show a PS only once they got it twice
/// unchanged: faster scrolling leaves them blank or showing a mix of windows.
pub const PS_MIN_INTERVAL: Duration = Duration::from_secs(2);

/// Map text to what RDS receivers display reliably (ASCII), at most `max` chars.
pub fn sanitize(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(max.min(text.len()));
    for c in text.chars() {
        if out.len() == max {
            break;
        }
        let mapped = match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a',
            'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => 'A',
            'è' | 'é' | 'ê' | 'ë' => 'e',
            'È' | 'É' | 'Ê' | 'Ë' => 'E',
            'ì' | 'í' | 'î' | 'ï' => 'i',
            'Ì' | 'Í' | 'Î' | 'Ï' => 'I',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' => 'o',
            'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' => 'O',
            'ù' | 'ú' | 'û' | 'ü' => 'u',
            'Ù' | 'Ú' | 'Û' | 'Ü' => 'U',
            'ñ' => 'n',
            'Ñ' => 'N',
            'ç' => 'c',
            'Ç' => 'C',
            '’' | '‘' | '`' | '´' => '\'',
            '“' | '”' => '"',
            '–' | '—' => '-',
            '\t' | '\n' | '\r' => ' ',
            c if c.is_ascii() && !c.is_ascii_control() => c,
            _ => continue,
        };
        out.push(mapped);
    }
    out
}

/// Expand `$SONG_NAME`, `$ARTIST_NAME`, ... in `pattern`.
pub fn format(pattern: &str, info: &TrackInfo) -> String {
    let get = |v: &Option<String>| v.clone().unwrap_or_default();
    let duration = info.duration_secs.map(|s| format!("{}:{:02}", s as u64 / 60, s as u64 % 60)).unwrap_or_default();
    let mut s = pattern
        .replace("$SONG_NAME", &get(&info.title))
        .replace("$ARTIST_NAME", &get(&info.artist))
        .replace("$ALBUM_NAME", &get(&info.album))
        .replace("$SONG_YEAR", &get(&info.year))
        .replace("$YEAR", &get(&info.year))
        .replace("$GENRE", &get(&info.genre))
        .replace("$DURATION", &duration);
    // A missing field must not leave "Title - " or " - Artist" behind.
    s = s.trim().trim_matches('-').trim().to_string();
    if s.is_empty() { get(&info.title) } else { s }
}

/// Fixed-width windows over `text`, advancing `step` characters at a time,
/// the last one aligned to the end. Text that fits yields a single window.
pub fn windows(text: &str, width: usize, step: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= width {
        return vec![text.to_string()];
    }
    let mut out = Vec::new();
    let mut start = 0;
    loop {
        if start + width >= chars.len() {
            out.push(chars[chars.len() - width..].iter().collect());
            break;
        }
        out.push(chars[start..start + width].iter().collect());
        // Never skip characters, whatever `charsJump` says.
        start += step.clamp(1, width);
    }
    out
}

/// Cycles through the windows of a text at a fixed interval.
#[derive(Debug)]
pub struct Scroller {
    frames: Vec<String>,
    idx: usize,
    interval: Duration,
    next: Instant,
    sent_static: bool,
}

impl Scroller {
    pub fn new(text: &str, width: usize, step: usize, interval: Duration) -> Self {
        Scroller { frames: windows(text, width, step), idx: 0, interval, next: Instant::now(), sent_static: false }
    }

    /// The window to show now, if it changed. Text that fits is reported once.
    pub fn tick(&mut self, now: Instant) -> Option<&str> {
        if self.frames.len() == 1 {
            if self.sent_static {
                return None;
            }
            self.sent_static = true;
            return Some(&self.frames[0]);
        }
        if now < self.next {
            return None;
        }
        self.next = now + self.interval;
        let i = self.idx;
        self.idx = (self.idx + 1) % self.frames.len();
        Some(&self.frames[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_maps_and_truncates() {
        assert_eq!(sanitize("Città è bella", 64), "Citta e bella");
        assert_eq!(sanitize("Beyoncé – Halo", 8), "Beyonce ");
        assert_eq!(sanitize("日本語abc", 8), "abc");
        assert_eq!(sanitize("no limit", usize::MAX), "no limit");
    }

    #[test]
    fn format_pattern() {
        let info = TrackInfo { title: Some("Halo".into()), artist: Some("Beyonce".into()), ..Default::default() };
        assert_eq!(format("$ARTIST_NAME - $SONG_NAME", &info), "Beyonce - Halo");
        let no_artist = TrackInfo { title: Some("Halo".into()), ..Default::default() };
        assert_eq!(format("$ARTIST_NAME - $SONG_NAME", &no_artist), "Halo");
    }

    #[test]
    fn scrolling_windows() {
        assert_eq!(windows("short", 8, 6), vec!["short"]);
        assert_eq!(windows("ABCDEFGHIJKLMN", 8, 6), vec!["ABCDEFGH", "GHIJKLMN"]);
        assert_eq!(windows("ABCDEFGHIJ", 8, 1), vec!["ABCDEFGH", "BCDEFGHI", "CDEFGHIJ"]);
        // A jump wider than the window would skip text.
        assert_eq!(windows("ABCDEFGHIJKLMNOPQR", 8, 20), vec!["ABCDEFGH", "IJKLMNOP", "KLMNOPQR"]);
    }

    #[test]
    fn scroller_static_text_sent_once() {
        let mut s = Scroller::new("hello", 64, 6, Duration::from_secs(3));
        let t = Instant::now();
        assert_eq!(s.tick(t), Some("hello"));
        assert_eq!(s.tick(t + Duration::from_secs(10)), None);
    }

    #[test]
    fn scroller_cycles() {
        let mut s = Scroller::new("ABCDEFGHIJ", 8, 1, Duration::from_secs(1));
        let t = Instant::now();
        let got: Vec<String> = (0..4).filter_map(|i| s.tick(t + Duration::from_secs(i)).map(String::from)).collect();
        assert_eq!(got, vec!["ABCDEFGH", "BCDEFGHI", "CDEFGHIJ", "ABCDEFGH"]);
    }
}
