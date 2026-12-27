use super::*;
use std::time::Instant;

#[test]
fn lower_key_release_consumes_only_the_current_press() {
    let mut editor = Composition::default();
    editor.lower_press(7);
    editor.lower_press(8);
    assert!(!editor.lower_release(7));
    assert!(editor.lower_release(8));
    assert!(!editor.lower_release(8));
}

fn lookup(language: Language, spelling: &str) -> Composition {
    let mut state = Composition {
        language,
        spelling: spelling.into(),
        ..Default::default()
    };
    state.update();
    state
}

#[test]
fn pinyin_and_kana_offer_hanzi_kanji_readings_and_literal_fallback() {
    for (reading, word) in [
        ("nihao", "你好"),
        ("youxi", "游戏"),
        ("ni'hao", "你好"),
        ("sousuo", "搜索"),
    ] {
        let state = lookup(Language::Pinyin, reading);
        assert_eq!(state.choices[0].as_ref(), word);
        assert_eq!(state.choices.last().unwrap().as_ref(), reading);
    }
    let state = lookup(Language::Japanese, "toukyou");
    assert_eq!(state.choices[0].as_ref(), "とうきょう");
    assert_eq!(state.choices[1].as_ref(), "トウキョウ");
    assert_eq!(state.choices[2].as_ref(), "東京");
    assert_eq!(lookup(Language::Pinyin, "zzzz").choices, ["zzzz"]);
    assert_eq!(lookup(Language::Pinyin, "").choices.len(), 0);
    let most = lookup(Language::Pinyin, "yi");
    assert_eq!(most.choices.len(), 257);
    assert!(matches!(most.choices[255], Cow::Borrowed(_)));
}

#[test]
fn paging_and_replacing_spelling_never_leave_an_old_candidate_selected() {
    let mut state = lookup(Language::Pinyin, "shi");
    assert!(state.choices.len() > PAGE);
    state.select(-1);
    assert_eq!(state.selected, state.choices.len() - 1);
    state.select(1);
    assert_eq!(state.selected, 0);
    state.select(PAGE as isize);
    assert_eq!(state.selected, PAGE);
    state.select(-(PAGE as isize));
    assert_eq!(state.selected, 0);
    state.select(1);
    state.spelling = "youxi".into();
    state.update();
    assert_eq!(state.selected, 0);
    assert_eq!(state.choices[0], "游戏");
}

#[test]
#[ignore = "offline sample, run alone with --nocapture"]
fn composition_sample() {
    for lang in [Language::Pinyin, Language::Japanese] {
        let mut samples = Vec::with_capacity(10000);
        for _ in 0..2000 {
            for text in ["yi", "yu", "shouji", "toukyou", "arigatougozaimashita"] {
                let before = Instant::now();
                std::hint::black_box(lookup(lang, text));
                samples.push(before.elapsed());
            }
        }
        let first = samples[0];
        samples.sort_unstable();
        eprintln!(
            "{lang:?} first {first:?}, 10000 lookups p50={:?} p95={:?} p99={:?}",
            samples[5000], samples[9500], samples[9900]
        );
    }
}
