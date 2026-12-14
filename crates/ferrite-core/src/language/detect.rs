use ferrite_ctx::{ArenaString, ArenaVec};
use ropey::Rope;

mod patterns;

/// returns language with highest score
#[profiling::function]
fn score_languages(possible_matches: &[&'static str], text: &Rope) -> Option<(&'static str, i32)> {
    let arena = ferrite_ctx::Ctx::arena();

    let mut result = ArenaVec::new_in(&arena);
    let mut text_short = ArenaString::with_capacity_in(8192, &arena);

    for language in possible_matches {
        let Some(patterns) = patterns::get_language_patterns(language) else {
            continue;
        };

        text_short.clear();
        text_short.extend(text.slice(..text.len_chars().min(8192)).chunks());

        let mut total = 0;
        for (pattern, score) in patterns {
            for _ in pattern.find_iter(&text_short) {
                total += score;
            }
        }
        result.push((*language, total));
    }

    result.sort_by_key(|v| -v.1);

    return result.first().copied();
}

#[profiling::function]
pub fn detect_language(
    possible_matches: &[&'static str],
    text: Rope,
    min_score: i32,
) -> Option<&'static str> {
    tracing::debug!("possible_matches: {possible_matches:?}");
    let Some((language, score)) = score_languages(possible_matches, &text) else {
        return possible_matches.first().map(|v| &**v);
    };
    tracing::debug!("top scoring language: {} {}", language, score);
    if score > min_score {
        Some(language)
    } else {
        None
    }
}
