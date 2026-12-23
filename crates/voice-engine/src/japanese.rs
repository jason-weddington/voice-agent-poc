//! Japanese text as words, with the reading of each part written in kanji.
//!
//! [`split_japanese`] analyzes text with the IPADIC dictionary, corrects the readings it gets
//! wrong on everyday words, and joins its small pieces into words as a reader sees them. A word
//! whose reading depends on meaning (人気, 市場, 一日) keeps its most common one.

mod readings;

use std::sync::LazyLock;

use lindera::mode::Mode;
use lindera::segmenter::Segmenter;
use lindera::token::Token;

/// One word of Japanese text: punctuation, spaces and Latin text come as words too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JapaneseWord {
    /// The word as written. A verb or adjective keeps its endings; particles stand alone.
    pub text: String,
    /// The smaller pieces the analyzer found, which join back into `text`.
    pub pieces: Vec<String>,
    /// `text` cut where kanji and other writing meet; the parts join back into `text`.
    pub parts: Vec<JapanesePart>,
}

/// A stretch of a word that either has one reading or needs none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JapanesePart {
    /// The text as written.
    pub text: String,
    /// The hiragana reading of a part with kanji. `None` for parts without kanji, and for kanji
    /// the dictionary does not know.
    pub reading: Option<String>,
}

/// One piece from the analyzer, or a stretch it skipped.
struct Morpheme {
    surface: String,
    start: usize,
    end: usize,
    /// Part of speech: the first two IPADIC fields.
    class: String,
    subclass: String,
    conjugation: String,
    form: String,
    base: String,
    /// Hiragana.
    reading: Option<String>,
    /// Read together with the piece before it, whose reading covers both.
    fused: bool,
}

impl Morpheme {
    /// Text the analyzer gave no token for, such as spaces.
    fn skipped(surface: &str, start: usize) -> Self {
        Self {
            surface: surface.to_owned(),
            start,
            end: start.saturating_add(surface.len()),
            class: String::new(),
            subclass: String::new(),
            conjugation: String::new(),
            form: String::new(),
            base: String::new(),
            reading: None,
            fused: false,
        }
    }

    fn from_token(surface: &str, token: &mut Token<'_>) -> Self {
        let mut morpheme = Self::skipped(surface, token.byte_start);
        let details = token.details();
        let field = |index: usize| {
            details
                .get(index)
                .copied()
                .filter(|value| *value != "*")
                .unwrap_or_default()
                .to_owned()
        };
        morpheme.class = field(0);
        morpheme.subclass = field(1);
        morpheme.conjugation = field(4);
        morpheme.form = field(5);
        morpheme.base = field(6);
        let reading = field(7);
        morpheme.reading = (!reading.is_empty()).then(|| hiragana(&reading));
        morpheme
    }

    fn is_numeral(&self) -> bool {
        self.class == "名詞" && self.subclass == "数"
    }
}

/// What a word being built is, which decides what may join it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Head {
    Verb,
    Adjective,
    Noun,
    Prefix,
    Other,
}

fn head_of(morpheme: &Morpheme) -> Head {
    match morpheme.class.as_str() {
        "動詞" => Head::Verb,
        "形容詞" => Head::Adjective,
        "名詞" => Head::Noun,
        "接頭詞" => Head::Prefix,
        _ => Head::Other,
    }
}

/// The head of the word after `next` joins it, or `None` when `next` starts a new word.
fn joined(head: Head, previous: &Morpheme, next: &Morpheme) -> Option<Head> {
    if previous.end != next.start {
        return None;
    }
    let predicate = matches!(head, Head::Verb | Head::Adjective);
    let surface = next.surface.as_str();
    let joins = match (next.class.as_str(), next.subclass.as_str()) {
        _ if next.fused => true,
        ("名詞" | "動詞", _) if head == Head::Prefix => return Some(head_of(next)),
        ("名詞", "数") => previous.is_numeral() || previous.surface == "何",
        ("名詞", "接尾") => head == Head::Noun || predicate,
        ("名詞", _) => surface == "月" && previous.is_numeral(),
        // 勉強する is one verb.
        ("動詞", "自立") if previous.subclass == "サ変接続" => {
            return next
                .conjugation
                .starts_with("サ変・スル")
                .then_some(Head::Verb);
        }
        ("動詞", "接尾") => predicate,
        // Contractions of ている and the like; いる itself stands as its own word.
        ("動詞", "非自立") => {
            predicate
                && matches!(
                    next.base.as_str(),
                    "てる" | "でる" | "ちゃう" | "じゃう" | "とく" | "どく" | "ちまう"
                )
        }
        ("形容詞", "接尾") => predicate || head == Head::Noun,
        ("形容詞", "非自立") => previous.class == "動詞" && previous.form.starts_with("連用"),
        ("助動詞", _) => {
            predicate || (previous.class == "助動詞" && matches!(surface, "た" | "う" | "ん"))
        }
        ("助詞", "接続助詞") => {
            predicate
                && matches!(
                    surface,
                    "て" | "で" | "ば" | "ちゃ" | "じゃ" | "ながら" | "つつ"
                )
        }
        ("助詞", "並立助詞") => predicate && matches!(surface, "たり" | "だり"),
        _ => false,
    };
    joins.then_some(head)
}

fn is_kanji(character: char) -> bool {
    matches!(
        character,
        '々' | '〆'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{3FFFF}'
    )
}

/// Katakana as hiragana; everything else unchanged.
fn hiragana(text: &str) -> String {
    text.chars()
        .map(|character| match character {
            'ァ'..='ヶ' => u32::from(character)
                .checked_sub(0x60)
                .and_then(char::from_u32)
                .unwrap_or(character),
            _ => character,
        })
        .collect()
}

/// Splits text into stretches of kanji and stretches of everything else.
fn runs(text: &str) -> Vec<(String, bool)> {
    let mut runs: Vec<(String, bool)> = Vec::new();
    for character in text.chars() {
        let kanji = is_kanji(character);
        match runs.last_mut() {
            Some((run, last)) if *last == kanji => run.push(character),
            _ => runs.push((character.to_string(), kanji)),
        }
    }
    runs
}

/// Gives each kanji stretch its share of `reading`, using the kana between them as anchors.
fn align(runs: &[(String, bool)], reading: &str) -> Option<Vec<Option<String>>> {
    let Some(((run, kanji), rest)) = runs.split_first() else {
        return reading.is_empty().then(Vec::new);
    };
    if !*kanji {
        let remainder = reading.strip_prefix(hiragana(run).as_str())?;
        let mut aligned = align(rest, remainder)?;
        aligned.insert(0, None);
        return Some(aligned);
    }
    reading.char_indices().find_map(|(index, character)| {
        let (share, remainder) =
            reading.split_at_checked(index.checked_add(character.len_utf8())?)?;
        let mut aligned = align(rest, remainder)?;
        aligned.insert(0, Some(share.to_owned()));
        Some(aligned)
    })
}

/// Cuts `text`, read as `reading`, into parts and adds them to `parts`.
fn push_parts(parts: &mut Vec<JapanesePart>, text: &str, reading: Option<&str>) {
    let runs = runs(text);
    let has_kanji = runs.iter().any(|(_, kanji)| *kanji);
    let cut: Vec<(String, Option<String>)> = match reading.filter(|_| has_kanji) {
        None => vec![(text.to_owned(), None)],
        Some(reading) => match align(&runs, reading) {
            Some(shares) => runs.into_iter().map(|(run, _)| run).zip(shares).collect(),
            None => vec![(text.to_owned(), Some(reading.to_owned()))],
        },
    };
    for (run, share) in cut {
        // Neighbouring stretches without kanji are one part.
        let plain = share.is_none() && !run.chars().any(is_kanji);
        match parts.last_mut() {
            Some(last) if plain && !last.text.chars().any(is_kanji) => last.text.push_str(&run),
            _ => parts.push(JapanesePart {
                text: run,
                reading: share,
            }),
        }
    }
}

fn word(morphemes: &[Morpheme]) -> JapaneseWord {
    let mut parts = Vec::new();
    let mut surface = String::new();
    let mut reading = None;
    for morpheme in morphemes {
        if !morpheme.fused {
            push_parts(&mut parts, &surface, reading);
            surface.clear();
            reading = morpheme.reading.as_deref();
        }
        surface.push_str(&morpheme.surface);
    }
    push_parts(&mut parts, &surface, reading);
    parts.retain(|part| !part.text.is_empty());
    JapaneseWord {
        text: morphemes.iter().map(|m| m.surface.as_str()).collect(),
        pieces: morphemes.iter().map(|m| m.surface.clone()).collect(),
        parts,
    }
}

/// Loaded on first use and kept for the life of the process.
static SEGMENTER: LazyLock<Result<Segmenter, String>> = LazyLock::new(|| {
    let dictionary = lindera::dictionary::load_dictionary("embedded://ipadic")
        .map_err(|error| format!("cannot load the Japanese dictionary: {error}"))?;
    Ok(Segmenter::new(Mode::Normal, dictionary, None))
});

/// The analyzer's pieces, with any text it skipped, covering `text` from end to end.
fn analyze(text: &str) -> Result<Vec<Morpheme>, String> {
    let segmenter = SEGMENTER.as_ref().map_err(Clone::clone)?;
    let tokens = segmenter
        .segment(text.into())
        .map_err(|error| format!("cannot analyze the Japanese text: {error}"))?;
    let mut morphemes = Vec::new();
    let mut covered = 0;
    let slice = |from: usize, to: usize| {
        text.get(from..to)
            .ok_or_else(|| "the Japanese analyzer returned a broken word boundary".to_owned())
    };
    for mut token in tokens {
        if token.byte_start > covered {
            morphemes.push(Morpheme::skipped(
                slice(covered, token.byte_start)?,
                covered,
            ));
        }
        let surface = slice(token.byte_start, token.byte_end)?;
        covered = token.byte_end;
        morphemes.push(Morpheme::from_token(surface, &mut token));
    }
    if covered < text.len() {
        morphemes.push(Morpheme::skipped(slice(covered, text.len())?, covered));
    }
    Ok(morphemes)
}

/// Returns the words of `text` in order. Their `text`s join back into `text` exactly.
///
/// The first call loads the dictionary.
///
/// # Errors
///
/// Returns a message when the dictionary cannot be loaded or the text cannot be analyzed.
pub fn split_japanese(text: &str) -> Result<Vec<JapaneseWord>, String> {
    let mut morphemes = analyze(text)?;
    readings::correct(&mut morphemes);

    let mut words = Vec::new();
    let mut pending: Vec<Morpheme> = Vec::new();
    let mut head = Head::Other;
    for morpheme in morphemes {
        let next_head = pending
            .last()
            .and_then(|previous| joined(head, previous, &morpheme));
        if let Some(next_head) = next_head {
            head = next_head;
        } else {
            if !pending.is_empty() {
                words.push(word(&pending));
                pending.clear();
            }
            head = head_of(&morpheme);
        }
        pending.push(morpheme);
    }
    if !pending.is_empty() {
        words.push(word(&pending));
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everyday and lesson sentences, each kanji part followed by its reading in brackets.
    const SENTENCES: &[&str] = &[
        "覚[おぼ]えます。",
        "昨日[きのう]、映画[えいが]を見[み]に行[い]きました。",
        "ペンを使[つか]ってください。",
        "日本[にほん]へ行[い]きたいです。",
        "今[いま]、ご飯[はん]を食[た]べてる。",
        "朝[あさ]ご飯[はん]を食[た]べています。",
        "私[わたし]は学生[がくせい]です。",
        "毎朝[まいあさ]六[ろく]時[じ]に起[お]きます。",
        "駅[えき]はどこですか。",
        "これをください。",
        "お母[かあ]さんは料理[りょうり]が上手[じょうず]です。",
        "お父[とう]さんと兄[にい]さんと姉[ねえ]さん。",
        "二人[ふたり]で行[い]きます。",
        "一人[ひとり]で来[き]ました。",
        "二十日[はつか]に帰[かえ]ります。",
        "鉛筆[えんぴつ]を一[いっ]本[ぽん]ください。",
        "傘[かさ]が三[さん]本[ぼん]あります。",
        "あと三[さん]分[ぷん]です。",
        "この辺[へん]にありますか。",
        "後[あと]で電話[でんわ]します。",
        "食[た]べた後[あと]で寝[ね]ます。",
        "日本[にほん]に住[す]んでいます。",
        "今日[きょう]は暑[あつ]いですね。",
        "明日[あした]また会[あ]いましょう。",
        "何[なん]時[じ]ですか。",
        "何[なに]か飲[の]みますか。",
        "大人[おとな]は千[せん]円[えん]です。",
        "勉強[べんきょう]しなければならない。",
        "写真[しゃしん]を見[み]せてもらえませんか。",
        "静[しず]かな部屋[へや]で本[ほん]を読[よ]んでいました。",
        "値段[ねだん]は高[たか]くなかった。",
        "いい天気[てんき]だ。",
        "私[わたし]達[たち]は友達[ともだち]です。",
        "風邪[かぜ]をひきました。",
        "明後日[あさって]は雨[あめ]です。",
        "一昨日[おととい]の夜[よる]、角[かど]を曲[ま]がった。",
        "今朝[けさ]は寒[さむ]かった。",
        "今年[ことし]の梅雨[つゆ]は長[なが]い。",
        "果物[くだもの]を買[か]いました。",
        "眼鏡[めがね]と時計[とけい]。",
        "新[あたら]しい車[くるま]を買[か]い物[もの]に使[つか]う。",
        "彼[かれ]の方[ほう]が背[せ]が高[たか]い。",
        "駅[えき]の近[ちか]くに他[ほか]の店[みせ]がある。",
        "この本[ほん]の中[なか]には何[なに]もない。",
        "風[かぜ]が強[つよ]いです。",
        "お金[かね]を払[はら]って切符[きっぷ]を買[か]った。",
        "このケーキは美味[おい]しそうだ。",
        "子供[こども]が野菜[やさい]を食[た]べられる。",
        "図書館[としょかん]で勉強[べんきょう]する。",
        "友達[ともだち]と遊[あそ]ぶ。",
        "仕事[しごと]を手伝[てつだ]う。",
        "人々[ひとびと]が公園[こうえん]を歩[ある]いている。",
        "先生[せんせい]に聞[き]いてみます。",
        "電車[でんしゃ]で会社[かいしゃ]に通[かよ]っています。",
        "土曜日[どようび]は掃除[そうじ]と洗濯[せんたく]をします。",
        "右[みぎ]に曲[ま]がると銀行[ぎんこう]があります。",
        "水[みず]を一杯[いっぱい]飲[の]みたい。",
        "部屋[へや]に猫[ねこ]が二[に]匹[ひき]います。",
        "人気[にんき]のない道[みち]は怖[こわ]い。",
        "朝[あさ]の市場[しじょう]は賑[にぎ]やかです。",
        "一[いち]日[にち]中[じゅう]雨[あめ]でした。",
    ];

    /// Words of [`SENTENCES`] whose reading depends on meaning (ひとけ, いちば, ついたち), so only
    /// their most common reading is given and it is not checked.
    const DEPENDS_ON_MEANING: &[&str] = &["人気", "市場", "一日"];

    /// Numbers with counters, and longer words that begin with a counter.
    const COUNTED: &[(&str, &str)] = &[
        ("一人", "ひとり"),
        ("二人", "ふたり"),
        ("三人", "さんにん"),
        ("四人", "よにん"),
        ("七人", "ななにん"),
        ("十四人", "じゅうよにん"),
        ("一日", "いちにち"),
        ("二日", "ふつか"),
        ("三日", "みっか"),
        ("四日", "よっか"),
        ("五日", "いつか"),
        ("六日", "むいか"),
        ("七日", "なのか"),
        ("八日", "ようか"),
        ("九日", "ここのか"),
        ("十日", "とおか"),
        ("十四日", "じゅうよっか"),
        ("十七日", "じゅうしちにち"),
        ("二十日", "はつか"),
        ("二十四日", "にじゅうよっか"),
        ("一本", "いっぽん"),
        ("二本", "にほん"),
        ("三本", "さんぼん"),
        ("六本", "ろっぽん"),
        ("八本", "はっぽん"),
        ("十本", "じゅっぽん"),
        ("百本", "ひゃっぽん"),
        ("三百本", "さんびゃっぽん"),
        ("何本", "なんぼん"),
        ("一匹", "いっぴき"),
        ("三匹", "さんびき"),
        ("六匹", "ろっぴき"),
        ("一杯", "いっぱい"),
        ("三杯", "さんばい"),
        ("八杯", "はっぱい"),
        ("一分", "いっぷん"),
        ("三分", "さんぷん"),
        ("四分", "よんぷん"),
        ("五分", "ごふん"),
        ("十五分", "じゅうごふん"),
        ("一回", "いっかい"),
        ("六回", "ろっかい"),
        ("十回", "じゅっかい"),
        ("一個", "いっこ"),
        ("八個", "はっこ"),
        ("一歳", "いっさい"),
        ("八歳", "はっさい"),
        ("十歳", "じゅっさい"),
        ("二十歳", "はたち"),
        ("一階", "いっかい"),
        ("三階", "さんがい"),
        ("六階", "ろっかい"),
        ("何階", "なんがい"),
        ("四時", "よじ"),
        ("七時", "しちじ"),
        ("九時", "くじ"),
        ("四月", "しがつ"),
        ("七月", "しちがつ"),
        ("九月", "くがつ"),
        ("十二月", "じゅうにがつ"),
        ("四年", "よねん"),
        ("九年", "きゅうねん"),
        ("三百", "さんびゃく"),
        ("六百", "ろっぴゃく"),
        ("八百", "はっぴゃく"),
        ("何百", "なんびゃく"),
        ("三千", "さんぜん"),
        ("八千", "はっせん"),
        ("一千", "いっせん"),
        ("何千", "なんぜん"),
        ("一ヶ月", "いっかげつ"),
        ("一週間", "いっしゅうかん"),
        ("二日間", "ふつかかん"),
        ("三日間旅行しました", "みっかかんりょこうしました"),
        ("四日間", "よっかかん"),
        ("五日間", "いつかかん"),
        ("十日間", "とおかかん"),
        ("二十日間", "はつかかん"),
        ("一日間", "いちにちかん"),
        ("四時間寝ました", "よじかんねました"),
        ("今は四時半です", "いまはよじはんです"),
        ("九時間", "くじかん"),
        ("九時半", "くじはん"),
        ("七時間", "しちじかん"),
        ("四年生です", "よねんせいです"),
        ("四年間", "よねんかん"),
        ("四年代", "よねんだい"),
        ("四年度", "よねんど"),
        ("一分間", "いっぷんかん"),
        ("三分間", "さんぷんかん"),
        ("十分間", "じゅっぷんかん"),
        ("何分かかりますか", "なんぷんかかりますか"),
        ("二分後", "にふんご"),
        ("九分前", "きゅうふんまえ"),
        ("十分後", "じゅっぷんご"),
        ("何月ですか", "なんがつですか"),
        ("何月に行きますか", "なんがつにいきますか"),
        ("何月何日", "なんがつなんにち"),
        ("何杯目", "なんばいめ"),
        ("何本分", "なんぼんぶん"),
        ("一回分", "いっかいぶん"),
        ("一回生", "いっかいせい"),
        ("八歳児", "はっさいじ"),
    ];

    fn words(text: &str) -> Vec<JapaneseWord> {
        split_japanese(text).expect("the text splits")
    }

    /// The text with each reading in brackets after its part.
    fn annotated(text: &str) -> String {
        words(text)
            .iter()
            .flat_map(|word| &word.parts)
            .map(|part| match &part.reading {
                Some(reading) => format!("{}[{reading}]", part.text),
                None => part.text.clone(),
            })
            .collect()
    }

    /// An annotated sentence without its readings.
    fn plain(annotated: &str) -> String {
        let mut inside = false;
        annotated
            .chars()
            .filter(|character| {
                let bracket = matches!(character, '[' | ']');
                if bracket {
                    inside = *character == '[';
                }
                !bracket && !inside
            })
            .collect()
    }

    fn texts(text: &str) -> Vec<String> {
        words(text).into_iter().map(|word| word.text).collect()
    }

    fn joined_text(words: &[JapaneseWord]) -> String {
        words.iter().map(|word| word.text.as_str()).collect()
    }

    /// The readings of the parts of `text`, run together.
    fn reading(text: &str) -> String {
        words(text)
            .iter()
            .flat_map(|word| &word.parts)
            .map(|part| part.reading.as_deref().unwrap_or(&part.text))
            .collect()
    }

    fn parts(text: &str) -> Vec<(String, Option<String>)> {
        words(text)
            .into_iter()
            .flat_map(|word| word.parts)
            .map(|part| (part.text, part.reading))
            .collect()
    }

    fn part(text: &str, reading: Option<&str>) -> (String, Option<String>) {
        (text.to_owned(), reading.map(str::to_owned))
    }

    #[test]
    fn sentences_join_back_and_read_as_stated() {
        assert!(SENTENCES.len() >= 60, "{} sentences", SENTENCES.len());
        for expected in SENTENCES {
            let input = plain(expected);
            let words = words(&input);
            assert_eq!(joined_text(&words), input);
            for word in &words {
                assert_eq!(word.pieces.concat(), word.text, "pieces in {input}");
                let parts: String = word.parts.iter().map(|part| part.text.as_str()).collect();
                assert_eq!(parts, word.text, "parts in {input}");
            }
            let mut actual = annotated(&input);
            let mut expected = (*expected).to_owned();
            for word in DEPENDS_ON_MEANING {
                for text in [&mut actual, &mut expected] {
                    if let Some((before, rest)) = text.split_once(&format!("{word}["))
                        && let Some((_, after)) = rest.split_once(']')
                    {
                        *text = format!("{before}{word}{after}");
                    }
                }
            }
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn a_word_keeps_the_analyzer_pieces() {
        let words = words("覚えます");
        assert_eq!(words.len(), 1);
        assert_eq!(words[0].pieces, ["覚え", "ます"]);
    }

    #[test]
    fn readings_follow_the_neighbouring_words() {
        for (text, expected) in [
            ("昨日行った。", "きのういった。"),
            ("行ったり来たり", "いったりきたり"),
            ("行った方がいい", "いったほうがいい"),
            ("会を行った", "かいをおこなった"),
            ("何ですか", "なんですか"),
            ("何の本", "なんのほん"),
            ("何人", "なんにん"),
            ("食べた後で", "たべたあとで"),
            ("三時十分", "さんじじゅっぷん"),
        ] {
            assert_eq!(reading(text), expected, "{text}");
        }
    }

    #[test]
    fn numbers_and_counters_change_their_sounds() {
        for (text, expected) in COUNTED {
            assert_eq!(reading(text), *expected, "{text}");
        }
    }

    #[test]
    fn digits_keep_no_reading_and_change_their_counter() {
        assert_eq!(parts("3本"), [part("3", None), part("本", Some("ぼん"))]);
        assert_eq!(parts("2人"), [part("2人", Some("ふたり"))]);
        assert_eq!(parts("20日"), [part("20日", Some("はつか"))]);
        assert_eq!(parts("5月"), [part("5", None), part("月", Some("がつ"))]);
        assert_eq!(parts("10分"), [part("10", None), part("分", Some("ぷん"))]);
    }

    #[test]
    fn words_keep_their_endings_and_particles_stand_alone() {
        for word in [
            "覚えます",
            "行きました",
            "使って",
            "行きたいです",
            "食べてる",
            "三本",
        ] {
            assert_eq!(texts(word), [word]);
        }
        assert_eq!(
            texts("私は本を机に置く"),
            ["私", "は", "本", "を", "机", "に", "置く"]
        );
        assert_eq!(texts("食べています"), ["食べて", "います"]);
    }

    #[test]
    fn kanji_and_kana_are_separate_parts() {
        assert_eq!(
            parts("覚えます"),
            [part("覚", Some("おぼ")), part("えます", None)]
        );
        assert_eq!(
            parts("新しい"),
            [part("新", Some("あたら")), part("しい", None)]
        );
        assert_eq!(
            parts("買い物"),
            [
                part("買", Some("か")),
                part("い", None),
                part("物", Some("もの"))
            ]
        );
    }

    #[test]
    fn empty_text_has_no_words() {
        assert_eq!(split_japanese(""), Ok(Vec::new()));
    }

    #[test]
    fn spaces_and_latin_text_survive() {
        for text in [
            "Where is the station?",
            "two  spaces   and\na line break ",
            "To ask, say 駅はどこですか。",
            " \n ",
        ] {
            let words = words(text);
            assert_eq!(joined_text(&words), text);
            for part in words.iter().flat_map(|word| &word.parts) {
                assert!(
                    part.reading.is_none() || part.text.chars().any(is_kanji),
                    "{part:?}"
                );
            }
        }
    }

    #[test]
    fn an_unknown_kanji_has_no_reading() {
        let text = "これは龘です。";
        assert_eq!(joined_text(&words(text)), text);
        assert!(parts(text).contains(&part("龘", None)));
    }
}
