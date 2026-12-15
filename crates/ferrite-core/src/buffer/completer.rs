use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use ferrite_utility::words;
use ropey::Rope;

use crate::{buffer::Instant, timer::Timer};

pub struct CompletionSource {
    pub words: Arc<Mutex<Vec<String>>>,
    pub debounce_timer: Timer,
}

impl CompletionSource {
    pub fn new() -> Self {
        Self {
            words: Arc::new(Mutex::new(Vec::new())),
            debounce_timer: Timer::default(),
        }
    }

    pub fn update_words(&mut self, rope: Rope) {
        if self.debounce_timer.every(Duration::from_secs(3)) {
            let words = self.words.clone();
            tracing::debug!("update words in buffer");
            rayon::spawn(move || {
                let start = Instant::now();
                let w = words::parse_words(&rope);
                tracing::info!(
                    "parsed {} words in {:?}",
                    w.len(),
                    Instant::now().duration_since(start)
                );
                *words.lock().unwrap() = w;
            });
        }
    }
}

impl Default for CompletionSource {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for CompletionSource {
    fn clone(&self) -> Self {
        Self {
            words: Arc::new(Mutex::new(self.words.lock().unwrap().clone())),
            debounce_timer: self.debounce_timer.clone(),
        }
    }
}

#[derive(Clone)]
pub struct Completer {
    pub matching_words: Vec<String>,
    pub last_query: String,
    pub visible: bool,
    pub index: usize,
}

impl Completer {
    pub fn new() -> Self {
        Self {
            matching_words: Vec::new(),
            last_query: String::new(),
            visible: false,
            index: 0,
        }
    }

    pub fn can_complete(&self) -> bool {
        self.visible && !self.matching_words.is_empty()
    }

    pub fn get_completion(&self) -> String {
        self.matching_words[self.index].clone()
    }

    pub fn next(&mut self) {
        self.index += 1;
        if self.index >= self.matching_words.len() {
            self.index = 0;
        }
    }

    pub fn prev(&mut self) {
        if self.index == 0 {
            self.index = self.matching_words.len().saturating_sub(1);
            return;
        }
        self.index -= 1;
    }

    #[profiling::function]
    pub fn update_query(&mut self, words: Arc<Mutex<Vec<String>>>, query: String) {
        let start = Instant::now();
        tracing::debug_span!("update_query");
        self.last_query.clear();
        self.last_query.push_str(&query);

        if query.is_empty() {
            self.matching_words.clear();
            self.index = 0;
            return;
        }

        let guard = words.lock().unwrap();
        let matches = {
            profiling::scope!("fuzzy search");
            let pattern = nucleo::pattern::Pattern::new(
                &query,
                nucleo::pattern::CaseMatching::Smart,
                nucleo::pattern::Normalization::Smart,
                nucleo::pattern::AtomKind::Fuzzy,
            );

            let mut config = nucleo::Config::DEFAULT;
            config.prefer_prefix = true;
            let mut matcher = nucleo::Matcher::new(config);

            pattern.match_list(&*guard, &mut matcher)
        };
        tracing::info!(
            "fuzzy searching {} words, with query {}, matched {} in {:?}",
            guard.len(),
            query,
            matches.len(),
            Instant::now().duration_since(start)
        );

        self.matching_words.clear();
        self.matching_words
            .extend(matches.into_iter().map(|(m, _)| m.clone()));
        self.index = 0;
        if self.matching_words.is_empty() {
            self.visible = false;
        }
    }
}

impl Default for Completer {
    fn default() -> Self {
        Self::new()
    }
}
