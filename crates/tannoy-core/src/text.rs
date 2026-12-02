//! Text for the bar and the drawer.

/// Shortens `text` to at most `max` characters, ending at a word boundary
/// with a real ellipsis, never in the middle of a word. Only a first word
/// longer than `max` on its own is cut.
pub fn ellipsize(text: &str, max: usize) -> String {
    let text = text.trim();
    let n = text.chars().count();
    if n <= max {
        return text.to_string();
    }
    if max == 0 {
        return String::new();
    }
    // Room for the ellipsis.
    let keep: String = text.chars().take(max - 1).collect();
    let next = text.chars().nth(max - 1);
    let mut cut = if next.is_some_and(char::is_whitespace) {
        // The cut lands exactly between words.
        keep.as_str()
    } else {
        match keep.rfind(char::is_whitespace) {
            Some(i) => &keep[..i],
            None => keep.as_str(),
        }
    };
    // Do not leave a dangling separator: "Artist ·…" or "Title,…".
    loop {
        let t = cut.trim_end();
        let t = t.trim_end_matches([',', ';', ':', '-', '\u{b7}', '|', '/', '(', '[', '&']);
        let t = t.trim_end();
        if t.len() == cut.len() {
            break;
        }
        cut = t;
    }
    if cut.is_empty() {
        cut = keep.as_str();
    }
    format!("{cut}\u{2026}")
}

/// Longest text kept from a player. Nothing shows more.
pub const MAX_TEXT: usize = 500;

/// Text from a player (a title, an artist, a name), safe to show: control
/// characters and line breaks become spaces, so a title cannot forge lines,
/// push the drawer's controls off the screen or send escape sequences to a
/// terminal; characters that reorder the text around them are dropped; and
/// it is cut at [`MAX_TEXT`] characters.
pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(4 * MAX_TEXT));
    let mut space = false;
    for c in s.chars() {
        match c {
            // Bidirectional embeddings, overrides and isolates.
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => continue,
            c if c.is_control() || c.is_whitespace() => space = !out.is_empty(),
            c => {
                if std::mem::take(&mut space) {
                    out.push(' ');
                }
                out.push(c);
            }
        }
    }
    match out.char_indices().nth(MAX_TEXT) {
        Some((i, _)) => out[..i].trim_end().to_string(),
        None => out,
    }
}

/// Shortens a URL for a log line.
pub fn short(s: &str) -> String {
    match s.char_indices().nth(200) {
        Some((i, _)) => format!("{}\u{2026}", &s[..i]),
        None => s.to_string(),
    }
}

/// Escapes text for Pango markup (waybar renders module text and tooltips
/// as markup).
pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Microseconds as `3:07` or `1:02:03`.
pub fn clock(us: u64) -> String {
    let s = us / 1_000_000;
    let (h, m, s) = (s / 3600, (s % 3600) / 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_untouched() {
        assert_eq!(
            ellipsize("Daft Punk · Get Lucky", 40),
            "Daft Punk · Get Lucky"
        );
    }

    #[test]
    fn never_cuts_mid_word() {
        let t = "StarTalk · Why We Haven\u{2019}t Reached Superintelligence, with David Krakauer";
        let e = ellipsize(t, 40);
        assert_eq!(e, "StarTalk · Why We Haven\u{2019}t Reached\u{2026}");
        assert!(e.chars().count() <= 40);
        // The cut falls on a word boundary of the original.
        let stem = e.trim_end_matches('\u{2026}');
        assert!(t[stem.len()..].starts_with(' '));
    }

    #[test]
    fn drops_a_dangling_separator() {
        assert_eq!(
            ellipsize("StarTalk · Superintelligence", 12),
            "StarTalk\u{2026}"
        );
        assert_eq!(ellipsize("One, two three", 9), "One, two\u{2026}");
        assert_eq!(ellipsize("One, two three", 8), "One\u{2026}");
    }

    #[test]
    fn exact_boundary() {
        // "Daft Punk" is 9 chars; the 10th is a space.
        assert_eq!(ellipsize("Daft Punk Get Lucky", 10), "Daft Punk\u{2026}");
    }

    #[test]
    fn one_long_word_is_cut() {
        assert_eq!(ellipsize("Supercalifragilistic", 8), "Superca\u{2026}");
        assert_eq!(ellipsize("abc", 0), "");
    }

    #[test]
    fn counts_characters_not_bytes() {
        let e = ellipsize("Sigur Rós · Hoppípolla með", 20);
        assert!(e.chars().count() <= 20);
        assert_eq!(e, "Sigur Rós\u{2026}");
    }

    #[test]
    fn clocks() {
        assert_eq!(clock(187_000_000), "3:07");
        assert_eq!(clock(4_669_981_000), "1:17:49");
        assert_eq!(clock(0), "0:00");
    }

    #[test]
    fn player_text_is_cleaned() {
        assert_eq!(clean("  Get\tLucky \r\n live "), "Get Lucky live");
        assert_eq!(clean("a\u{1b}]52;c;aGk=\u{7}b"), "a ]52;c;aGk= b");
        assert_eq!(clean("x\u{2028}y\u{0}z"), "x y z");
        assert_eq!(clean("\u{202e}evil\u{2066}"), "evil");
        assert_eq!(clean("caf\u{e9} \u{1f3b5}"), "caf\u{e9} \u{1f3b5}");
        assert_eq!(clean(&"\u{e9}".repeat(9000)).chars().count(), MAX_TEXT);
        assert_eq!(clean("\n\n"), "");
        assert_eq!(short("ab"), "ab");
        assert_eq!(short(&"x".repeat(900)).chars().count(), 201);
    }

    #[test]
    fn escapes_markup() {
        assert_eq!(escape("Tom & Jerry <live>"), "Tom &amp; Jerry &lt;live&gt;");
    }
}
