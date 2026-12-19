//! The name a video is delivered under (plan P12.11): `{INDEX}_{JOURNALIST}_{KEYWORD}`,
//! built in one place for every job and every preview.
//!
//! The owner's rule (2026-10-17): strictly `[A-Z0-9_]`, at most [`MAX_LEN`]
//! characters before the `_N` delivery adds on a collision. Greek is written
//! in Latin by the house ELOT 743 transliteration ([`crate::translit`]);
//! inside a part, every other character becomes `_`, runs of `_` collapse to
//! one and no part starts or ends with one. An empty part takes its fill-in
//! (`1`, `MCR`, `ASSET`).
//!
//! Only the file name follows this rule. A job's stored fields (its
//! journalist above all: `PAPA-DAKI` is the roster's identity) are not
//! changed by it, so a slug is never split back into parts: whoever needs to
//! know whether a slug is the house name compares it with `compose` of the
//! stored fields.

use crate::translit::translit;

/// Longest slug, before delivery's `_N`.
pub const MAX_LEN: usize = 60;
/// Longest index (story number) in a name; `01`, `12`, `03A` in practice.
/// Room for the longest typed index, the letter of a second video and the
/// `0` a one-digit number gets (P21.2).
pub const MAX_INDEX: usize = 11;
/// Longest index a person may type (P12.11b), the form's `maxlength`. With
/// the letter a second video of the same story gets (`…A`, `…B`) and the
/// leading `0` it still fits in [`MAX_INDEX`], so the letter is never cut off
/// and two videos never compose to the same name.
pub const MAX_TYPED_INDEX: usize = 9;
/// A part that has to be cut keeps at least this much.
const MIN_PART: usize = 2;

/// One part in the file-name alphabet: transliterated, upper case,
/// `[A-Z0-9]` runs joined by single `_`. Empty when nothing is left.
pub fn part(raw: &str) -> String {
    let mut out = String::new();
    for c in translit(raw.trim()).to_uppercase().chars() {
        if c.is_ascii_uppercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    trim_end(out)
}

fn trim_end(mut s: String) -> String {
    while s.ends_with('_') {
        s.pop();
    }
    s
}

/// `s` cut to `len` characters (it is ASCII), without a trailing `_`.
fn cut(s: &str, len: usize) -> String {
    trim_end(s.chars().take(len).collect())
}

/// The story number with at least two digits (P21.2): a number of one digit
/// gets a leading `0` (`1` → `01`, `3A` → `03A`); `12`, `123` and an index
/// that does not start with a digit stay as they are.
fn pad_index(index: &str) -> String {
    let mut digits = index.chars().take(2).map(|c| c.is_ascii_digit());
    match (digits.next(), digits.next()) {
        (Some(true), Some(true)) => index.to_string(),
        (Some(true), _) => format!("0{index}"),
        _ => index.to_string(),
    }
}

/// The delivered name for these fields, without `.mxf`. When the three do not
/// fit in [`MAX_LEN`], the keyword is cut first, then the journalist, each to
/// no less than two characters; the index has at least two digits
/// (`01_…`, P21.2) and is capped at [`MAX_INDEX`].
pub fn compose(index: &str, journalist: &str, keyword: &str) -> String {
    compose_with(true, index, journalist, keyword)
}

/// Whether `slug` is the house name of these stored fields: what [`compose`]
/// makes of them, or what it made before P21.2 (`1_…`, no leading `0`), so a
/// job queued before the upgrade is still recognised.
pub fn is_house_slug(slug: &str, index: &str, journalist: &str, keyword: &str) -> bool {
    slug == compose(index, journalist, keyword) || slug == compose_with(false, index, journalist, keyword)
}

fn compose_with(pad: bool, index: &str, journalist: &str, keyword: &str) -> String {
    let fill = |p: String, fallback: &str| if p.is_empty() { fallback.to_string() } else { p };
    let index = fill(part(index), "1");
    let index = cut(&if pad { pad_index(&index) } else { index }, MAX_INDEX);
    let mut journalist = fill(part(journalist), "MCR");
    let mut keyword = fill(part(keyword), "ASSET");

    // Two separators and the index come first; the rest is for the other two.
    let room = MAX_LEN - 2 - index.len();
    let mut over = (journalist.len() + keyword.len()).saturating_sub(room);
    if over > 0 {
        let keep = keyword.len().saturating_sub(over).max(MIN_PART.min(keyword.len()));
        over -= keyword.len() - keep;
        keyword = cut(&keyword, keep);
    }
    if over > 0 {
        let keep = journalist.len().saturating_sub(over).max(MIN_PART.min(journalist.len()));
        journalist = cut(&journalist, keep);
    }
    format!("{index}_{journalist}_{keyword}")
}

/// Longest journalist token in a day folder's name (P18.3).
const MAX_DAY_FOLDER_TOKEN: usize = 40;

/// The per-journalist day folder in the watchfolder (P18.3):
/// `{TOKEN}_{YYYY-MM-DD}`, for example `PAPADAKI_2026-12-09`. The token is
/// the journalist's file-name [`part`] (ELOT 743, `[A-Z0-9_]`, `MCR` when
/// empty, as in [`compose`]), taken through it again here so the name is one
/// path component whatever it is given: no separator, no `.` at all (so no
/// `..`, no trailing dot and no `CON.x` reserved form), no space, never empty.
pub fn day_folder_name(token: &str, date: chrono::NaiveDate) -> String {
    let token = cut(&part(token), MAX_DAY_FOLDER_TOKEN);
    let token = if token.is_empty() { "MCR".to_string() } else { token };
    format!("{token}_{}", date.format("%Y-%m-%d"))
}

/// A name [`day_folder_name`] makes: a `[A-Z0-9_]` token, `_`, a real date.
pub fn is_day_folder_name(name: &str) -> bool {
    let Some((token, date)) = name.len().checked_sub(11).filter(|&i| name.is_char_boundary(i)).map(|i| name.split_at(i)) else {
        return false;
    };
    let Some(date) = date.strip_prefix('_') else {
        return false;
    };
    !token.is_empty()
        && token.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok_and(|d| d.format("%Y-%m-%d").to_string() == date)
}

/// Longest subject in a mail folder's name (P21.1).
pub const MAX_MAIL_FOLDER_SUBJECT: usize = 32;
/// Most digits a mail folder's number may have in a recognised name.
const MAX_MAIL_FOLDER_DIGITS: usize = 4;

/// The folder of one mail inside a journalist's day folder (P21.1):
/// `{NN}_{SUBJECT}`, for example `01_EPITHESI_STI_RIAZAN`. NN is the mail's
/// running number that day with at least two digits (the P21.2 rule; `0` is
/// taken as `1`); SUBJECT is the subject's file-name [`part`] cut to
/// [`MAX_MAIL_FOLDER_SUBJECT`], `EMAIL` when nothing is left. One path
/// component, as [`day_folder_name`]: no separator, no `.`, no space, never empty.
pub fn mail_folder_name(number: u32, subject: &str) -> String {
    let subject = cut(&part(subject), MAX_MAIL_FOLDER_SUBJECT);
    let subject = if subject.is_empty() { "EMAIL".to_string() } else { subject };
    format!("{}_{subject}", pad_index(&number.max(1).to_string()))
}

/// A name [`mail_folder_name`] makes: 2 to 4 digits, `_`, `[A-Z0-9]` runs
/// joined by single `_`. Never a day folder's name (that has a `-`) and never
/// `Ingested`.
pub fn is_mail_folder_name(name: &str) -> bool {
    let Some((number, subject)) = name.split_once('_') else {
        return false;
    };
    name.len() <= MAX_MAIL_FOLDER_DIGITS + 1 + MAX_MAIL_FOLDER_SUBJECT
        && (2..=MAX_MAIL_FOLDER_DIGITS).contains(&number.len())
        && number.bytes().all(|b| b.is_ascii_digit())
        && !subject.is_empty()
        && subject.split('_').all(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
}

/// The running number at the front of a mail folder's name (`02_X` → 2).
pub fn mail_folder_number(name: &str) -> Option<u32> {
    let digits: String = name.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(y: i32, m: u32, d: u32) -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    /// P18.3: the day folder's name, and the guard that keeps it one safe path component.
    #[test]
    fn a_day_folder_is_the_token_and_the_date() {
        assert_eq!(day_folder_name("PAPADAKI", day(2026, 12, 9)), "PAPADAKI_2026-12-09");
        assert_eq!(day_folder_name("MCR", day(2026, 12, 9)), "MCR_2026-12-09");
        assert_eq!(day_folder_name("", day(2026, 12, 9)), "MCR_2026-12-09");
        assert_eq!(day_folder_name("Παπαδάκη", day(2026, 12, 31)), "PAPADAKI_2026-12-31");
        assert_eq!(day_folder_name("PAPADAKI", day(2027, 1, 1)), "PAPADAKI_2027-01-01");
        // The roster token of a two-word surname (P18.11).
        assert_eq!(day_folder_name("NEA-KRITI", day(2026, 12, 9)), "NEA_KRITI_2026-12-09");
        assert_eq!(compose("1", "NEA-KRITI", "X"), "01_NEA_KRITI_X");
        // A reserved device name is safe with the date after it (no dot, never bare).
        assert_eq!(day_folder_name("CON", day(2026, 12, 9)), "CON_2026-12-09");
        assert_eq!(day_folder_name("con.txt", day(2026, 12, 9)), "CON_TXT_2026-12-09");
        for raw in [r"..\..\X", "../../X", "A/B", r"A\B", "C:X", "X.", "X ", "..", ".", " ", "A:..\\", "X...", "NUL"] {
            let name = day_folder_name(raw, day(2026, 12, 9));
            assert!(!name.contains(['\\', '/', ':', '.', ' ']), "{raw:?} gave {name:?}");
            assert!(name.ends_with("_2026-12-09") && name.len() > 11, "{raw:?} gave {name:?}");
            let comps: Vec<_> = std::path::Path::new(&name).components().collect();
            assert_eq!(comps.len(), 1, "{raw:?} gave more than one path component: {name:?}");
            assert!(matches!(comps[0], std::path::Component::Normal(_)), "{raw:?} gave {comps:?}");
            assert!(is_day_folder_name(&name), "{raw:?} gave {name:?}, which is not recognised");
        }
        assert_eq!(day_folder_name(&"X".repeat(200), day(2026, 12, 9)).len(), 40 + 11);
    }

    #[test]
    fn only_day_folder_names_are_recognised() {
        for yes in ["PAPADAKI_2026-12-09", "MCR_2026-01-01", "A_B_2026-12-31", "1_2026-12-09"] {
            assert!(is_day_folder_name(yes), "{yes}");
        }
        for no in ["sub", "_2026-12-09", "sfakiotaki_2026-12-09", "X_2026-13-01", "X_2026-02-30", "X_2026-1-1", "X-2026-12-09", "X_2026-12-09.tmp", "Χ_2026-12-09", "A B_2026-12-09", ""] {
            assert!(!is_day_folder_name(no), "{no}");
        }
    }

    /// P21.1: a mail's folder, and the guard that keeps it one safe path component.
    #[test]
    fn a_mail_folder_is_the_number_and_the_subject() {
        assert_eq!(mail_folder_name(1, "Επίθεση στη Ριαζάν"), "01_EPITHESI_STI_RIAZAN");
        assert_eq!(mail_folder_name(12, "Επίθεση στη Ριαζάν"), "12_EPITHESI_STI_RIAZAN");
        assert_eq!(mail_folder_name(100, "Επίθεση στη Ριαζάν"), "100_EPITHESI_STI_RIAZAN");
        assert_eq!(mail_folder_name(0, "Επίθεση στη Ριαζάν"), "01_EPITHESI_STI_RIAZAN");
        assert_eq!(mail_folder_name(3, ""), "03_EMAIL");
        let long = mail_folder_name(1, &"Σ".repeat(200));
        assert_eq!(long, format!("01_{}", "S".repeat(MAX_MAIL_FOLDER_SUBJECT)));
        assert!(is_mail_folder_name(&long), "{long}");
        // A cut that lands on a `_` does not leave it at the end.
        let cut_on_sep = mail_folder_name(1, &format!("{} B", "A".repeat(MAX_MAIL_FOLDER_SUBJECT)));
        assert!(!cut_on_sep.ends_with('_') && is_mail_folder_name(&cut_on_sep), "{cut_on_sep}");
        assert_eq!(mail_folder_number("02_X"), Some(2));
        assert_eq!(mail_folder_number("100_X"), Some(100));
        assert_eq!(mail_folder_number("X"), None);
        for raw in [r"..\..\X", "../../X", "A/B", r"A\B", "C:X", "X.", "X ", "..", ".", " ", "NUL", "CON", "Ingested", "😀😀"] {
            let name = mail_folder_name(7, raw);
            assert!(!name.contains(['\\', '/', ':', '.', ' ']), "{raw:?} gave {name:?}");
            let comps: Vec<_> = std::path::Path::new(&name).components().collect();
            assert_eq!(comps.len(), 1, "{raw:?} gave more than one path component: {name:?}");
            assert!(matches!(comps[0], std::path::Component::Normal(_)), "{raw:?} gave {comps:?}");
            assert!(is_mail_folder_name(&name), "{raw:?} gave {name:?}, which is not recognised");
            assert!(!is_day_folder_name(&name), "{raw:?} gave {name:?}, a day folder's name");
            assert!(!name.eq_ignore_ascii_case("Ingested"), "{raw:?} gave {name:?}");
            assert!(name.starts_with("07_"), "{raw:?} gave {name:?}");
        }
    }

    #[test]
    fn only_mail_folder_names_are_recognised() {
        for yes in ["01_X", "02_EPITHESI_STI_RIAZAN", "100_EMAIL", "9999_A1", "12_2026"] {
            assert!(is_mail_folder_name(yes), "{yes}");
        }
        let too_long = format!("9999_{}", "A".repeat(MAX_MAIL_FOLDER_SUBJECT + 1));
        for no in [
            "1_X", "01_x", "PAPADAKI_2026-12-09", "12_2026-12-09", "Ingested", "INGESTED", "01__X", "01_X_", "01_", "_X", "01",
            "12345_X", "01_X.tmp", "01_X Y", "AB_X", "", too_long.as_str(),
        ] {
            assert!(!is_mail_folder_name(no), "{no}");
        }
    }

    fn allowed(s: &str) -> bool {
        s.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    }

    #[test]
    fn a_hyphen_or_any_other_sign_becomes_one_underscore() {
        assert_eq!(compose("2-B", "Papa-Daki", "fire-in-the-hills"), "02_B_PAPA_DAKI_FIRE_IN_THE_HILLS");
        assert_eq!(compose("1", "PAPADAKI", "fire  in -- the \"hills\""), "01_PAPADAKI_FIRE_IN_THE_HILLS");
        assert_eq!(part("../../etc"), "ETC");
        assert_eq!(part("a\"b"), "A_B");
        assert_eq!(part("--x--"), "X");
    }

    #[test]
    fn greek_is_written_by_elot_743() {
        assert_eq!(compose("1", "Παπαδάκη", "Σεισμός Ηράκλειο"), "01_PAPADAKI_SEISMOS_IRAKLEIO");
        assert_eq!(compose("3α", "MCR", "ΚΙΝΗΤΟΠΟΙΗΣΗ"), "03A_MCR_KINITOPOIISI");
    }

    #[test]
    fn an_empty_part_takes_its_fill_in() {
        assert_eq!(compose("", "", ""), "01_MCR_ASSET");
        assert_eq!(compose("  ", "---", "!!"), "01_MCR_ASSET");
        assert_eq!(compose("5", "", "KAIROS"), "05_MCR_KAIROS");
    }

    #[test]
    fn the_house_names_stay_as_they_were() {
        // Parser keywords and roster surnames without signs: unchanged names.
        assert_eq!(compose("1", "MCR", "ASDC"), "01_MCR_ASDC");
        assert_eq!(compose("1A", "PAPADAKI", "SEISMOS"), "01A_PAPADAKI_SEISMOS");
        // What compose makes, compose keeps.
        let once = compose("2-B", "Papa-Daki", "fire in the hills");
        let parts: Vec<&str> = once.splitn(3, '_').collect();
        assert_eq!(part(&once), once);
        assert!(parts.len() == 3);
    }

    #[test]
    fn sixty_characters_at_most_the_keyword_cut_first() {
        let long_kw = "K".repeat(80);
        let s = compose("12", "PAPADAKI", &long_kw);
        assert_eq!(s.len(), MAX_LEN, "{s}");
        // The index and the journalist are whole; the keyword took the cut.
        assert!(s.starts_with("12_PAPADAKI_K"), "{s}");
        assert_eq!(s, format!("12_PAPADAKI_{}", "K".repeat(MAX_LEN - "12_PAPADAKI_".len())));
    }

    #[test]
    fn then_the_journalist_each_part_keeping_two() {
        let s = compose("1", &"J".repeat(80), &"K".repeat(80));
        assert_eq!(s.len(), MAX_LEN, "{s}");
        assert_eq!(s, format!("01_{}_KK", "J".repeat(MAX_LEN - "01__KK".len())));
        // Keyword first, even a short one: down to two, then the journalist takes the rest of the cut.
        let s = compose("1", &"J".repeat(80), "SEISMOS");
        assert_eq!(s, format!("01_{}_SE", "J".repeat(MAX_LEN - "01__SE".len())));
        // Only as much as needed: one character over costs the keyword one.
        // The index is `01` (two characters), so 49 + 7 fill the 60 exactly.
        assert_eq!(compose("1", &"J".repeat(49), "SEISMOS"), format!("01_{}_SEISMOS", "J".repeat(49)));
        assert_eq!(compose("1", &"J".repeat(49), "SEISMOS").len(), MAX_LEN, "exactly 60 is not cut");
        let s = compose("1", &"J".repeat(50), "SEISMOS");
        assert_eq!(s, format!("01_{}_SEISMO", "J".repeat(50)));
    }

    #[test]
    fn the_index_is_capped_at_eleven() {
        let s = compose("123456789012345", "MCR", "KAIROS");
        assert_eq!(s, "12345678901_MCR_KAIROS");
    }

    /// P21.2: the story number has at least two digits; longer ones and letters stay.
    #[test]
    fn a_single_digit_story_number_is_written_with_two() {
        assert_eq!(compose("1", "PAPADAKI", "SEISMOS"), "01_PAPADAKI_SEISMOS");
        assert!(compose("3A", "PAPADAKI", "SEISMOS").starts_with("03A_"));
        assert!(compose("1AA", "PAPADAKI", "SEISMOS").starts_with("01AA_"));
        assert!(compose("12", "PAPADAKI", "SEISMOS").starts_with("12_"));
        assert!(compose("123", "PAPADAKI", "SEISMOS").starts_with("123_"));
        assert!(compose("007", "PAPADAKI", "SEISMOS").starts_with("007_"));
        assert!(compose("0", "PAPADAKI", "SEISMOS").starts_with("00_"));
        assert_eq!(compose("", "", ""), "01_MCR_ASSET");
        assert!(compose("A", "PAPADAKI", "SEISMOS").starts_with("A_"));
        assert!(compose("9ABCDEFGH", "PAPADAKI", "SEISMOS").starts_with("09ABCDEFGH_"));
    }

    /// P21.2: a typed index of nine characters, a sibling letter and the leading `0`
    /// still fit, so the videos of one story keep different names.
    #[test]
    fn a_padded_typed_index_keeps_its_letters() {
        let typed = "1ABCDEFGH";
        assert_eq!(typed.len(), MAX_TYPED_INDEX);
        let names: Vec<String> = ["A", "B", "C"]
            .iter()
            .map(|letter| compose(&format!("{typed}{letter}"), "PAPADAKI", "SEISMOS"))
            .collect();
        assert!(names[0] != names[1] && names[1] != names[2] && names[0] != names[2], "{names:?}");
        for (name, letter) in names.iter().zip(["A", "B", "C"]) {
            assert!(name.starts_with(&format!("01ABCDEFGH{letter}_")), "{name}");
        }
    }

    /// P21.2: a job queued before the upgrade keeps its `1_…` slug; it is still the house name.
    #[test]
    fn the_legacy_unpadded_name_is_still_the_house_name() {
        assert!(is_house_slug("1_PAPADAKI_SEISMOS", "1", "PAPADAKI", "SEISMOS"));
        assert!(is_house_slug("01_PAPADAKI_SEISMOS", "1", "PAPADAKI", "SEISMOS"));
        assert!(is_house_slug("12_PAPADAKI_SEISMOS", "12", "PAPADAKI", "SEISMOS"));
        assert!(!is_house_slug("1_PAPADAKI_OTHER", "1", "PAPADAKI", "SEISMOS"));
        assert!(!is_house_slug("001_PAPADAKI_SEISMOS", "1", "PAPADAKI", "SEISMOS"));
        assert!(!is_house_slug("CUSTOM_NAME", "1", "PAPADAKI", "SEISMOS"));
    }

    #[test]
    fn a_typed_index_at_its_longest_keeps_the_videos_of_a_story_apart() {
        let typed = "9".repeat(MAX_TYPED_INDEX);
        let names: Vec<String> = ["A", "B", "C"]
            .iter()
            .map(|letter| compose(&format!("{typed}{letter}"), "PAPADAKI", "SEISMOS"))
            .collect();
        assert!(names[0] != names[1] && names[1] != names[2] && names[0] != names[2], "{names:?}");
        assert!(names[0].starts_with(&format!("{typed}A_")), "{}", names[0]);
    }

    #[test]
    fn a_cut_never_leaves_an_underscore_at_the_end() {
        // The keyword's cut lands on its `_`: dropped, the name ends in a letter.
        let journalist = "J".repeat(40);
        let room = MAX_LEN - "01__".len() - journalist.len(); // 17 for the keyword
        let keyword = format!("{}_{}", "A".repeat(room - 1), "B".repeat(10));
        let s = compose("1", &journalist, &keyword);
        assert!(!s.ends_with('_'), "{s}");
        assert!(s.len() <= MAX_LEN, "{s}");
        assert_eq!(s, format!("01_{journalist}_{}", "A".repeat(room - 1)));
    }

    #[test]
    fn every_name_is_in_the_alphabet_and_within_the_limit() {
        let samples = [
            ("", "", ""),
            ("1", "Παπαδάκη-Νικολάου", "Φωτιά στα Χανιά / 2ο μέρος"),
            ("9-Z", "o'brien", "émeute à Paris"),
            (&"9".repeat(30), &"Ω".repeat(50), &"x y ".repeat(40)),
            ("1", "AB", &"_".repeat(70)),
        ];
        for (i, j, k) in samples {
            let s = compose(i, j, k);
            assert!(allowed(&s), "{s}");
            assert!(s.len() <= MAX_LEN, "{s} is {} long", s.len());
            assert!(!s.ends_with('_') && !s.starts_with('_') && !s.contains("__"), "{s}");
        }
    }
}
