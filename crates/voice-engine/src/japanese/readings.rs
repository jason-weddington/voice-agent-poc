//! Where the dictionary's reading is wrong: a correction list, and the readings of numbers with
//! the counters after them.

use super::Morpheme;

/// Words the dictionary reads unusually: surface, dictionary reading, usual reading.
const CORRECTIONS: &[(&str, &str, &str)] = &[
    ("日本", "にっぽん", "にほん"),
    ("日本人", "にっぽんじん", "にほんじん"),
    ("明後日", "みょうごにち", "あさって"),
    ("一昨年", "いっさくねん", "おととし"),
    ("他", "た", "ほか"),
    ("角", "かく", "かど"),
    ("間", "ま", "あいだ"),
    ("大分", "おおいた", "だいぶ"),
    ("白髪", "はくはつ", "しらが"),
    ("木綿", "こわた", "もめん"),
    ("入り口", "いりくち", "いりぐち"),
    ("何時", "いつ", "なんじ"),
    ("何分", "なにぶん", "なんぷん"),
    ("二分", "にぶん", "にふん"),
    ("九分", "くぶ", "きゅうふん"),
    ("八百", "やお", "はっぴゃく"),
    // 後 alone, as in 食べた後で.
    ("後", "のち", "あと"),
    // 辺 alone, as in この辺. あたり is written 辺り.
    ("辺", "あたり", "へん"),
];

/// Words after which 何 is read なん.
const NAN_BEFORE: &[&str] = &[
    "百",
    "千",
    "万",
    "月",
    "杯",
    "本分",
    "だ",
    "だっ",
    "だろ",
    "です",
    "でし",
    "でしょ",
    "で",
    "と",
    "な",
    "なら",
    "の",
    "曜日",
];

/// Longer words the dictionary gives that begin with a counter: the word, the counter and the
/// counter's reading at the start of the word's reading.
const COMPOUNDS: &[(&str, &str, &str)] = &[
    ("日間", "日", "にち"),
    ("時間", "時", "じ"),
    ("時半", "時", "じ"),
    ("年生", "年", "ねん"),
    ("年間", "年", "ねん"),
    ("年代", "年", "ねん"),
    ("年度", "年", "ねん"),
    ("分間", "分", "ふん"),
    ("本分", "本", "ほん"),
    ("回分", "回", "かい"),
    ("回生", "回", "かい"),
    ("歳児", "歳", "さい"),
];

/// Days of the month, and counts of days, that are read as one word with their number.
const DAYS: &[(u64, &str)] = &[
    (2, "ふつか"),
    (3, "みっか"),
    (4, "よっか"),
    (5, "いつか"),
    (6, "むいか"),
    (7, "なのか"),
    (8, "ようか"),
    (9, "ここのか"),
    (10, "とおか"),
    (14, "じゅうよっか"),
    (20, "はつか"),
    (24, "にじゅうよっか"),
];

/// The last spoken part of a number, which decides how the next word sounds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ending {
    Digit(u32),
    Ten,
    Hundred,
    Thousand,
    TenThousand,
    /// 何.
    What,
    Other,
}

/// How one counter changes with the number before it.
struct Counter {
    surfaces: &'static [&'static str],
    /// Endings before which the number is clipped (いち to いっ).
    clipped: &'static [Ending],
    /// Readings of the counter after particular endings; otherwise the dictionary's.
    changes: &'static [(Ending, &'static str)],
}

use Ending::{Digit, Hundred, Ten, TenThousand, Thousand, What};

/// Endings that clip before an h, k or p sound.
const CLIPPED: &[Ending] = &[Digit(1), Digit(6), Digit(8), Ten, Hundred];

const COUNTERS: &[Counter] = &[
    Counter {
        surfaces: &["本"],
        clipped: CLIPPED,
        changes: &[
            (Digit(1), "ぽん"),
            (Digit(3), "ぼん"),
            (Digit(6), "ぽん"),
            (Digit(8), "ぽん"),
            (Ten, "ぽん"),
            (Hundred, "ぽん"),
            (Thousand, "ぼん"),
            (TenThousand, "ぼん"),
            (What, "ぼん"),
        ],
    },
    Counter {
        surfaces: &["匹"],
        clipped: CLIPPED,
        changes: &[
            (Digit(1), "ぴき"),
            (Digit(3), "びき"),
            (Digit(6), "ぴき"),
            (Digit(8), "ぴき"),
            (Ten, "ぴき"),
            (Hundred, "ぴき"),
            (Thousand, "びき"),
            (TenThousand, "びき"),
            (What, "びき"),
        ],
    },
    Counter {
        surfaces: &["杯"],
        clipped: CLIPPED,
        changes: &[
            (Digit(1), "ぱい"),
            (Digit(3), "ばい"),
            (Digit(6), "ぱい"),
            (Digit(8), "ぱい"),
            (Ten, "ぱい"),
            (Hundred, "ぱい"),
            (Thousand, "ばい"),
            (TenThousand, "ばい"),
            (What, "ばい"),
        ],
    },
    Counter {
        surfaces: &["分"],
        clipped: CLIPPED,
        changes: &[
            (Digit(1), "ぷん"),
            (Digit(3), "ぷん"),
            (Digit(4), "ぷん"),
            (Digit(6), "ぷん"),
            (Digit(8), "ぷん"),
            (Ten, "ぷん"),
            (Hundred, "ぷん"),
            (Thousand, "ぷん"),
            (TenThousand, "ぷん"),
            (What, "ぷん"),
        ],
    },
    Counter {
        surfaces: &["回", "個", "か月", "ヶ月", "カ月", "箇月"],
        clipped: CLIPPED,
        changes: &[],
    },
    Counter {
        surfaces: &["階"],
        clipped: CLIPPED,
        changes: &[(Digit(3), "がい"), (What, "がい")],
    },
    Counter {
        surfaces: &["歳", "才", "冊", "週間"],
        clipped: &[Digit(1), Digit(8), Ten],
        changes: &[],
    },
    Counter {
        surfaces: &["百"],
        clipped: &[Digit(1), Digit(6), Digit(8)],
        changes: &[
            (Digit(1), "ぴゃく"),
            (Digit(3), "びゃく"),
            (Digit(6), "ぴゃく"),
            (Digit(8), "ぴゃく"),
            (What, "びゃく"),
        ],
    },
    Counter {
        surfaces: &["千"],
        clipped: &[Digit(1), Digit(8)],
        changes: &[(Digit(3), "ぜん"), (What, "ぜん")],
    },
];

/// Replaces the dictionary's readings that are wrong for `morphemes`, in place.
pub(super) fn correct(morphemes: &mut [Morpheme]) {
    for index in 0..morphemes.len() {
        correct_word(morphemes, index);
        correct_counter(morphemes, index);
    }
}

/// Corrects one word by its own spelling and its neighbours.
fn correct_word(morphemes: &mut [Morpheme], index: usize) {
    let ten_minutes = morphemes
        .get(index.saturating_add(1))
        .is_some_and(|m| matches!(m.surface.as_str(), "後" | "前" | "半" | "ごろ"));
    let previous = index
        .checked_sub(1)
        .and_then(|i| morphemes.get(i))
        .map(|m| m.surface.clone())
        .unwrap_or_default();
    let next_takes_nan = morphemes
        .get(index.saturating_add(1))
        .is_some_and(|m| NAN_BEFORE.contains(&m.surface.as_str()));
    let Some(morpheme) = morphemes.get_mut(index) else {
        return;
    };
    let Some(reading) = morpheme.reading.as_deref() else {
        return;
    };
    let corrected = match (morpheme.surface.as_str(), reading) {
        // 行った is いった, except after を (会を行った).
        ("行っ", "おこなっ") if previous != "を" => Some("いっ"),
        // 十分 is じゅうぶん, but ten minutes after an hour and in 十分後.
        ("十分", "じゅうぶん") if previous == "時" || ten_minutes => Some("じゅっぷん"),
        // じゅう is "all through" (一日中), ちゅう "during" (午前中).
        ("中", "ちゅう") if matches!(previous.as_str(), "日" | "年" | "世界" | "今日") => {
            Some("じゅう")
        }
        ("何", "なに") if next_takes_nan => Some("なん"),
        (surface, reading) => CORRECTIONS
            .iter()
            .find(|(s, from, _)| *s == surface && *from == reading)
            .map(|(_, _, to)| *to),
    };
    if let Some(corrected) = corrected {
        morpheme.reading = Some(corrected.to_owned());
    }
}

/// Where the run of numerals that ends just before `index` starts.
fn number_start(morphemes: &[Morpheme], index: usize) -> usize {
    let mut start = index;
    while let Some(before) = start.checked_sub(1) {
        let joined = morphemes.get(before).zip(morphemes.get(start));
        if !joined.is_some_and(|(a, b)| (a.is_numeral() || a.surface == "何") && a.end == b.start)
        {
            break;
        }
        start = before;
    }
    start
}

fn digit(character: char) -> Option<u32> {
    match character {
        '0'..='9' => character.to_digit(10),
        '０'..='９' => u32::from(character).checked_sub(u32::from('０')),
        '一' => Some(1),
        '二' => Some(2),
        '三' => Some(3),
        '四' => Some(4),
        '五' => Some(5),
        '六' => Some(6),
        '七' => Some(7),
        '八' => Some(8),
        '九' => Some(9),
        '〇' | '零' => Some(0),
        _ => None,
    }
}

fn ending(number: &str) -> Ending {
    match number.chars().next_back() {
        Some('何') => What,
        Some('十') => Ten,
        Some('百') => Hundred,
        Some('千') => Thousand,
        Some('万') => TenThousand,
        Some(last) => match digit(last) {
            Some(0) => {
                let zeros = number.chars().rev().take_while(|c| digit(*c) == Some(0));
                match (zeros.count(), value(number)) {
                    (_, Some(0) | None) => Ending::Other,
                    (1, _) => Ten,
                    (2, _) => Hundred,
                    (3, _) => Thousand,
                    _ => TenThousand,
                }
            }
            Some(other) => Digit(other),
            None => Ending::Other,
        },
        None => Ending::Other,
    }
}

/// The value of a number written in digits or kanji, or `None` for 何 and the like.
fn value(number: &str) -> Option<u64> {
    let mut total: u64 = 0;
    let mut pending: u64 = 0;
    for character in number.chars() {
        let unit = match character {
            '十' => 10,
            '百' => 100,
            '千' => 1000,
            '万' => {
                total = total.saturating_add(pending).max(1).saturating_mul(10_000);
                pending = 0;
                continue;
            }
            other => {
                pending = pending
                    .saturating_mul(10)
                    .saturating_add(u64::from(digit(other)?));
                continue;
            }
        };
        total = total.saturating_add(pending.max(1).saturating_mul(unit));
        pending = 0;
    }
    Some(total.saturating_add(pending))
}

/// Shortens a numeral's last sound before a counter: いち to いっ, ひゃく to ひゃっ.
fn clip(reading: &str) -> String {
    let mut clipped = reading.to_owned();
    if matches!(clipped.pop(), Some('ち' | 'く' | 'う')) {
        clipped.push('っ');
        clipped
    } else {
        reading.to_owned()
    }
}

fn set_reading(morphemes: &mut [Morpheme], index: usize, reading: &str) {
    if let Some(morpheme) = morphemes.get_mut(index) {
        morpheme.reading = Some(reading.to_owned());
    }
}

/// Reads the numbers from `start` to the counter at `index` as one word with one reading.
fn fuse(morphemes: &mut [Morpheme], start: usize, index: usize, reading: &str) {
    set_reading(morphemes, start, reading);
    for morpheme in morphemes
        .iter_mut()
        .take(index.saturating_add(1))
        .skip(start.saturating_add(1))
    {
        morpheme.fused = true;
    }
}

/// Changes the reading of the word at `index`, and of the numeral before it, when it counts.
fn correct_counter(morphemes: &mut [Morpheme], index: usize) {
    let start = number_start(morphemes, index);
    let Some(last) = index.checked_sub(1).filter(|_| start < index) else {
        return;
    };
    let number: String = morphemes
        .iter()
        .take(index)
        .skip(start)
        .map(|m| m.surface.as_str())
        .collect();
    let Some(word) = morphemes.get(index) else {
        return;
    };
    // 時間 counts as 時 does; `tail` is what follows the counter's own reading.
    let (surface, tail) = COMPOUNDS
        .iter()
        .find_map(|(compound, counter, head)| {
            let tail = word.reading.as_deref()?.strip_prefix(head)?;
            (word.surface == *compound).then(|| ((*counter).to_owned(), tail.to_owned()))
        })
        .unwrap_or_else(|| (word.surface.clone(), String::new()));
    let ending = ending(&number);
    let value = value(&number);

    let whole = match (surface.as_str(), value) {
        ("人", Some(1)) => Some("ひとり"),
        ("人", Some(2)) => Some("ふたり"),
        ("歳" | "才", Some(20)) => Some("はたち"),
        ("日", Some(days)) => DAYS.iter().find(|(d, _)| *d == days).map(|(_, r)| *r),
        _ => None,
    };
    if let Some(reading) = whole {
        fuse(morphemes, start, index, &format!("{reading}{tail}"));
        return;
    }

    // 四 and 七 and 九 are read differently before some words.
    let numeral = match (surface.as_str(), ending) {
        ("人" | "年" | "時", Digit(4)) => Some("よ"),
        ("時" | "日" | "月", Digit(7)) => Some("しち"),
        ("時" | "日" | "月", Digit(9)) => Some("く"),
        ("月", Digit(4)) => Some("し"),
        _ => None,
    };
    let kanji_numeral = morphemes.get(last).and_then(|m| m.reading.clone());
    if let (Some(current), Some(numeral)) = (&kanji_numeral, numeral) {
        // Keep what comes before the digit in a numeral read as one word.
        let stem = ["よん", "なな", "きゅう"]
            .iter()
            .find_map(|sound| current.strip_suffix(sound));
        if let Some(stem) = stem {
            let reading = format!("{stem}{numeral}");
            set_reading(morphemes, last, &reading);
        }
    }

    if surface == "月" {
        set_reading(morphemes, index, &format!("がつ{tail}"));
        return;
    }
    let Some(counter) = COUNTERS
        .iter()
        .find(|c| c.surfaces.contains(&surface.as_str()))
    else {
        return;
    };
    if counter.clipped.contains(&ending)
        && let Some(current) = kanji_numeral
    {
        let reading = clip(&current);
        set_reading(morphemes, last, &reading);
    }
    if let Some((_, reading)) = counter.changes.iter().find(|(e, _)| *e == ending) {
        set_reading(morphemes, index, &format!("{reading}{tail}"));
    }
}
