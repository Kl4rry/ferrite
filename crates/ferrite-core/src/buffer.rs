use core::fmt;
use std::{
    cmp,
    collections::HashSet,
    fmt::Debug,
    fs, io,
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use cursor::{Cursor, Selection};
use encoding_rs::Encoding;
use ferrite_ctx::{ArenaVec, CollectIn};
use ferrite_geom::point::Point;
use ferrite_runtime::unique_id::UniqueId;
use ferrite_utility::{
    graphemes::RopeGraphemeExt,
    line_ending::{DEFAULT_LINE_ENDING, LineEnding, rope_end_without_line_ending},
    vec1::Vec1,
};
use ropey::{Rope, RopeSlice};
use search::search_rope;
use slotmap::{Key, SecondaryMap, SlotMap};

use self::{error::BufferError, history::History, search::BufferSearcher};
use super::{
    indent::Indentation,
    language::{get_language_from_path, syntax::Syntax},
};
use crate::{
    blame::Blame,
    buffer::{
        builder::BufferBuilder,
        completer::{Completer, CompletionSource},
        search::SearchOptions,
    },
    cmd::LineMoveDir,
    config::editor::IndentKind,
    event_loop_proxy::{EventLoopProxy, UserEvent, get_proxy},
    git::diff::GitDiff,
    language::{detect::detect_language, get_available_languages},
    workspace::persistance,
};

pub mod builder;
pub mod case;
pub mod completer;
pub mod cursor;
pub mod encoding;
pub mod error;
mod format;
mod history;
pub mod input;
pub mod read;
pub mod search;
pub mod write;

#[cfg(test)]
pub mod buffer_tests;

#[derive(Default, Clone, Copy, Debug)]
pub enum ViewDrag {
    Text,
    Scrollbar,
    #[default]
    None,
}

#[derive(Default)]
pub struct HighlightCache {
    pub start_byte: usize,
    pub end_byte: usize,
    pub history_epoch: usize,
    pub highlights: Vec<(Point<usize>, Point<usize>, ferrite_style::Style)>,
}

pub struct View {
    pub cursors: Vec1<Cursor>,
    pub line_pos: f64,
    pub col_pos: f64,
    pub clamp_cursor: bool,
    pub searcher: Option<BufferSearcher>,
    pub replacement: Option<String>,
    pub view_lines: usize,
    pub view_columns: usize,
    last_word_selected: Option<usize>,
    pub completer: Completer,
    pub drag: ViewDrag,
    pub highlight_cache: HighlightCache,
    unique_id: UniqueId,
}

impl Default for View {
    fn default() -> Self {
        Self {
            cursors: Vec1::default(),
            line_pos: 0.0,
            col_pos: 0.0,
            clamp_cursor: true,
            searcher: None,
            replacement: None,
            view_lines: 30,   // semi resonable default for first frame
            view_columns: 30, // semi resonable default for first frame
            last_word_selected: None,
            completer: Completer::new(),
            drag: ViewDrag::default(),
            highlight_cache: HighlightCache::default(),
            unique_id: UniqueId::new(),
        }
    }
}

impl Clone for View {
    fn clone(&self) -> Self {
        Self {
            cursors: self.cursors.clone(),
            line_pos: self.line_pos,
            col_pos: self.col_pos,
            clamp_cursor: self.clamp_cursor,
            searcher: None,    // TODO: fix
            replacement: None, // TODO: fix
            view_lines: self.view_lines,
            view_columns: self.view_columns,
            last_word_selected: self.last_word_selected,
            completer: self.completer.clone(),
            drag: ViewDrag::default(), // we do not clone that drag info as it should be pointless
            highlight_cache: HighlightCache::default(), // Not cloned as it is easily recreated
            unique_id: UniqueId::new(),
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.cursors.clone_from(&source.cursors);
        self.line_pos = source.line_pos;
        self.col_pos = source.col_pos;
        self.clamp_cursor = source.clamp_cursor;
        self.searcher = None; // TODO: fix
        self.replacement = None; // TODO: fix
        self.view_lines = source.view_lines;
        self.view_columns = source.view_columns;
        self.last_word_selected = source.last_word_selected;
        // TODO: the array of words used by the completer should be owned by the buffer
        // and each view should only keep info about the current completion.
        // but before that we just default it as this function is only called
        // when writing data to the main view
        self.completer = Default::default();
        self.drag = ViewDrag::default(); // we do not clone that drag info as it should be pointless
        self.highlight_cache = HighlightCache::default(); // Not cloned as it is easily recreated
        self.unique_id = UniqueId::new();
    }
}

impl View {
    pub fn coalesce_cursors(&mut self) {
        cursor::coalesce_cursors(&mut self.cursors);
    }

    pub fn line_pos_floored(&self) -> usize {
        self.line_pos.floor() as usize
    }

    pub fn col_pos_floored(&self) -> usize {
        self.col_pos.floor() as usize
    }

    pub fn unique_id(&self) -> UniqueId {
        self.unique_id
    }

    pub fn ensure_cursors_are_valid(&mut self, rope: &Rope) {
        let num_cursors = self.cursors.len();
        for i in 0..num_cursors {
            self.cursors[i].position = self.cursors[i].position.min(rope.len_bytes());
            self.cursors[i].anchor = self.cursors[i].anchor.min(rope.len_bytes());

            {
                while self.cursors[i].position != 0
                    && self.cursors[i].position != rope.len_bytes()
                    && !is_utf8_char_boundary(rope.byte(self.cursors[i].position))
                {
                    self.cursors[i].position = self.cursors[i].position.saturating_sub(1);
                }
                while self.cursors[i].anchor != 0
                    && self.cursors[i].anchor != rope.len_bytes()
                    && !is_utf8_char_boundary(rope.byte(self.cursors[i].anchor))
                {
                    self.cursors[i].anchor = self.cursors[i].anchor.saturating_sub(1);
                }
            }

            self.cursors[i].position =
                rope.ensure_grapheme_boundary_next_byte(self.cursors[i].position);
            self.cursors[i].anchor =
                rope.ensure_grapheme_boundary_next_byte(self.cursors[i].anchor);
        }
    }
}

slotmap::new_key_type! {
    pub struct ViewId;
}

pub struct Buffer {
    rope: Rope,
    pub views: SlotMap<ViewId, View>,
    pub main_view: View,
    last_used_view: ViewId,
    file: Option<PathBuf>,
    name: String,
    simple: bool,
    dirty: bool,
    pub read_only: bool,
    pub read_only_file: bool,
    pub encoding: &'static Encoding,
    pub indent: Indentation,
    pub conflicts: Arc<Mutex<Vec<(usize, usize, usize)>>>,
    pub blame: Blame,
    pub line_diff: GitDiff,
    pub last_edit_time: Instant,
    pub line_ending: LineEnding,
    pub last_interact_time: SystemTime,
    pub last_save_time: SystemTime,
    pub last_drag_selection_scroll: Instant,
    pub completion_source: CompletionSource,
    pub line_comment_tokens: Arc<[String]>,
    // syntax highlight
    syntax: Option<Syntax>,
    pub language_overridden: bool,
    pub history: History,
    // A flag to stop buffers from being autodeleted used so
    // that empty buffers tied to shell jobs do not get deleted
    pub non_disposable: bool,
}

impl Clone for Buffer {
    fn clone(&self) -> Self {
        let rope = self.rope.clone();
        let mut syntax = Syntax::new(get_proxy());
        if let Err(err) = syntax.set_language(self.language_name()) {
            tracing::error!("Error setting language: {err}");
        }
        syntax.update_text(rope.clone());

        Self {
            rope,
            file: self.file.clone(),
            name: self.name.clone(),
            simple: self.simple,
            dirty: self.dirty,
            read_only: self.read_only,
            read_only_file: self.read_only_file,
            line_ending: self.line_ending,
            encoding: self.encoding,
            indent: self.indent,
            syntax: Some(syntax),
            language_overridden: self.language_overridden,
            line_comment_tokens: self.line_comment_tokens.clone(),
            history: self.history.clone(),
            conflicts: Arc::new(Mutex::new(self.conflicts.lock().unwrap().clone())),
            last_edit_time: self.last_edit_time,
            last_interact_time: self.last_interact_time,
            last_save_time: self.last_save_time,
            last_used_view: self.last_used_view,
            last_drag_selection_scroll: self.last_drag_selection_scroll,
            views: self.views.clone(),
            main_view: self.main_view.clone(),
            completion_source: self.completion_source.clone(),
            blame: Blame::new(),
            line_diff: GitDiff::new(self.rope.clone()),
            non_disposable: self.non_disposable,
        }
    }
}

const SCRATCH_NAME: &str = "[scratch]";

impl Default for Buffer {
    fn default() -> Self {
        Self {
            rope: Rope::new(),
            file: None,
            name: String::from(SCRATCH_NAME),
            encoding: encoding_rs::UTF_8,
            indent: Indentation::default(),
            dirty: false,
            simple: false,
            read_only: false,
            read_only_file: false,
            line_ending: DEFAULT_LINE_ENDING,
            syntax: None,
            language_overridden: false,
            line_comment_tokens: Arc::new([]),
            history: History::default(),
            conflicts: Arc::new(Mutex::new(Vec::new())),
            last_edit_time: Instant::now(),
            last_interact_time: SystemTime::now(),
            last_save_time: SystemTime::now(),
            last_drag_selection_scroll: Instant::now(),
            last_used_view: ViewId::null(),
            views: SlotMap::with_key(),
            main_view: View::default(),
            completion_source: CompletionSource::new(),
            blame: Blame::new(),
            line_diff: GitDiff::new(Rope::new()),
            non_disposable: false,
        }
    }
}

impl fmt::Display for Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.rope)
    }
}

/// Init functions
#[profiling::all_functions]
impl Buffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn builder() -> BufferBuilder<'static> {
        BufferBuilder::new()
    }

    pub fn from_builder(builder: &mut BufferBuilder) -> Result<Self, io::Error> {
        fn make_absolute(path: &Path) -> Result<PathBuf, io::Error> {
            if path.has_root() {
                Ok(path.to_path_buf())
            } else {
                Ok(std::env::current_dir()?.join(path))
            }
        }

        fn get_file_name(path: &Path) -> Result<String, io::Error> {
            let Some(name) = path.file_name() else {
                return Err(io::Error::other("path has no filename name"));
            };
            Ok(name.to_string_lossy().into())
        }

        let (encoding, rope, path, name, read_only_file) = match &builder.source {
            builder::Source::File(file) => {
                let path = make_absolute(file)?;
                let name = get_file_name(&path)?;

                #[cfg(not(unix))]
                let read_only_file = {
                    let metadata = std::fs::metadata(&path)?;
                    metadata.permissions().readonly()
                };
                #[cfg(unix)]
                let read_only_file =
                    rustix::fs::access(&path, rustix::fs::Access::WRITE_OK).is_err();
                let (encoding, rope) = read::read_from_file(&path)?;
                (encoding, rope, Some(path), Some(name), read_only_file)
            }
            builder::Source::Bytes(bytes) => {
                let (encoding, rope) = read::read(*bytes)?;
                (
                    encoding,
                    rope,
                    builder.path.clone(),
                    builder.name.clone(),
                    false,
                )
            }
            builder::Source::Text(text) => (
                encoding_rs::UTF_8,
                Rope::from_str(text),
                builder.path.clone(),
                builder.name.clone(),
                false,
            ),
            builder::Source::Empty => (
                encoding_rs::UTF_8,
                Rope::new(),
                builder.path.clone(),
                builder.name.clone(),
                false,
            ),
        };

        let mut new = Self {
            rope,
            read_only_file,
            read_only: builder.read_only,
            name: name.unwrap_or_else(|| SCRATCH_NAME.to_string()),
            file: path,
            encoding,
            syntax: None,
            simple: builder.simple,
            ..Default::default()
        };
        if !builder.simple {
            new.find_conflicts();
            new.completion_source.update_words(new.rope.clone());
            if builder.blame {
                new.try_update_blame();
            }
            new.update_line_diff(true);
        }
        if builder.syntax {
            new.auto_detect_language(LanguageAutoDetect::All);
        }

        let name = new.language_name();
        if let Some(config) = &builder.config {
            let indent_kind = config
                .languages
                .languages
                .iter()
                .find(|language| language.name == name)
                .and_then(|language| language.default_indent)
                .unwrap_or_else(|| config.editor.default_indent);
            let default = match indent_kind {
                IndentKind::Spaces(spaces) => Indentation::Spaces(spaces),
                IndentKind::Tabs => Indentation::Tabs,
            };
            new.indent = Indentation::detect_indent_rope(new.rope().slice(..), default);
        }

        Ok(new)
    }

    pub fn auto_detect_language(&mut self, auto_detect_settings: LanguageAutoDetect) {
        if self.syntax.is_none() {
            self.syntax = Some(Syntax::new(get_proxy()));
        }

        let mut possible_matches = Vec::new();

        if matches!(
            auto_detect_settings,
            LanguageAutoDetect::Path | LanguageAutoDetect::All
        ) {
            if let Some(path) = self.file().or_else(|| Some(Path::new(self.name()))) {
                possible_matches = get_language_from_path(path);
            }

            if possible_matches.len() == 1 {
                match self
                    .syntax
                    .as_mut()
                    .unwrap()
                    .set_language(possible_matches[0])
                {
                    Ok(()) => {
                        let syntax = self.syntax.as_mut().unwrap();
                        syntax.update_text(self.rope.clone());
                    }
                    Err(err) => tracing::error!("Error setting language: {err}"),
                }
                return;
            }
        }

        if matches!(
            auto_detect_settings,
            LanguageAutoDetect::Content | LanguageAutoDetect::All
        ) {
            let mut min_score = 0;
            if possible_matches.is_empty() {
                possible_matches = get_available_languages();
                // If we don't have any alternatives we have a min score to not
                // get random false positives that don't really make any sense
                min_score = 5;
            }

            profiling::scope!("from content");
            let syntax = self.syntax.as_mut().unwrap();
            if let Some(language) = detect_language(&possible_matches, self.rope.clone(), min_score)
                && let Err(err) = syntax.set_language(language)
            {
                tracing::error!("Error setting language: {err}");
            }
            syntax.update_text(self.rope.clone());
        }
    }
}

#[profiling::all_functions]
impl Buffer {
    pub fn has_syntax(&self) -> bool {
        self.syntax.is_some()
    }

    pub fn set_text(&mut self, text: &str) {
        self.rope = Rope::from(text);
        if !self.simple {
            self.queue_syntax_update();
            self.find_conflicts();
            self.hide_completers();
            self.update_line_diff(false);
            self.try_update_blame();
        }
    }

    /// Replaces rope, moves all cursors to end of file and autoscrolls
    pub fn replace_rope(&mut self, rope: Rope) {
        let arena = ferrite_ctx::Ctx::arena();
        let added_lines = rope.len_lines().saturating_sub(self.rope.len_lines());
        let mut map = SecondaryMap::new();
        for view_id in self.views.keys() {
            let view = &self.views[view_id];
            if view.view_lines + view.line_pos_floored() >= self.rope.len_lines() {
                let space_left = (view.view_lines + view.line_pos_floored())
                    .saturating_sub(self.rope.len_lines());
                let scroll = added_lines.saturating_sub(space_left);
                map.insert(view_id, scroll);
            }
        }

        let before_len_bytes = self.rope.len_bytes();
        self.rope = rope;
        for view_id in ArenaVec::from_iter_in(self.views.keys(), &arena).into_iter() {
            if let Some(scroll) = map.get(view_id) {
                self.vertical_scroll(view_id, *scroll as f64);
            }
            let first_cursor = self.views[view_id].cursors.first();
            if self.views[view_id].cursors.len() == 1
                && first_cursor.position >= before_len_bytes
                && first_cursor.anchor >= before_len_bytes
            {
                // Disable cursor clamping here so pipe from shell command works
                let before = self.views[view_id].clamp_cursor;
                self.views[view_id].clamp_cursor = false;
                self.eof(view_id, false);
                self.views[view_id].clamp_cursor = before;
            }
        }
        self.ensure_every_cursor_is_valid();
        self.queue_syntax_update();
        self.find_conflicts();
        self.hide_completers();
    }

    pub fn cursor(&self, view_id: ViewId, cursor_index: usize) -> Cursor {
        self.views[view_id].cursors[cursor_index]
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn set_name(&mut self, name: String) {
        self.name = name;
    }

    pub fn language_name(&self) -> &str {
        match &self.syntax {
            Some(syntax) => syntax.get_language_name().unwrap_or("text"),
            None => "text",
        }
    }

    pub fn set_langauge(
        &mut self,
        language: &str,
        proxy: Box<dyn EventLoopProxy<UserEvent>>,
    ) -> anyhow::Result<()> {
        let syntax = match self.syntax.as_mut() {
            Some(syntax) => syntax,
            None => {
                self.syntax = Some(Syntax::new(proxy));
                self.syntax.as_mut().unwrap()
            }
        };
        syntax.set_language(language)?;
        syntax.update_text(self.rope.clone());
        Ok(())
    }

    pub fn rope(&self) -> &Rope {
        &self.rope
    }

    pub fn file(&self) -> Option<&Path> {
        self.file.as_deref()
    }

    pub fn directory(&self) -> Option<&Path> {
        self.file.as_ref().and_then(|path| path.parent())
    }

    pub fn set_file(&mut self, path: Option<impl Into<PathBuf>>) -> Result<(), std::io::Error> {
        let Some(path) = path else {
            self.file = None;
            self.name = SCRATCH_NAME.to_string();
            return Ok(());
        };
        let path = path.into();
        if path.to_string_lossy().ends_with(std::path::MAIN_SEPARATOR) {
            return Err(io::Error::other("File must have filename"));
        }
        let Some(name) = path.file_name() else {
            return Err(io::Error::other("File must have filename"));
        };
        self.name = name.to_string_lossy().into();
        let path = if path.is_absolute() {
            path
        } else {
            let cwd = std::env::current_dir()?;
            cwd.join(path)
        };
        self.update_line_diff(true);
        self.file = Some(path);
        Ok(())
    }

    pub fn line_pos(&self, view_id: ViewId) -> usize {
        self.views[view_id].line_pos_floored()
    }

    pub fn col_pos(&self, view_id: ViewId) -> usize {
        self.views[view_id].col_pos_floored()
    }

    pub fn len_lines(&self) -> usize {
        self.rope.len_lines()
    }

    pub fn cursors_view_pos(
        &self,
        view_id: ViewId,
        max_cols: usize,
        max_lines: usize,
    ) -> Vec<(usize, usize)> {
        let view = &self.views[view_id];
        let start_line = view.line_pos_floored();
        let end_line = std::cmp::min(self.rope.len_lines(), max_lines + view.line_pos_floored());
        let start_col = view.col_pos_floored();
        let end_col = view.col_pos_floored() + max_cols;

        let mut output = Vec::new();
        for i in 0..view.cursors.len() {
            let line = self.cursor_line_idx(view_id, i);
            let col = self.cursor_grapheme_column(view_id, i);
            if col >= start_col && col < end_col && line >= start_line && line < end_line {
                output.push((col - start_col, line - start_line))
            }
        }
        output
    }

    pub fn cursor_view_pos(
        &self,
        view_id: ViewId,
        cursor_idx: usize,
        max_cols: usize,
        max_lines: usize,
    ) -> Option<(usize, usize)> {
        let view = &self.views[view_id];
        let start_line = view.line_pos_floored();
        let end_line = std::cmp::min(self.rope.len_lines(), max_lines + view.line_pos_floored());
        let start_col = view.col_pos_floored();
        let end_col = view.col_pos_floored() + max_cols;

        let line = self.cursor_line_idx(view_id, cursor_idx);
        let col = self.cursor_grapheme_column(view_id, cursor_idx);
        if col >= start_col && col < end_col && line >= start_line && line < end_line {
            return Some((col - start_col, line - start_line));
        }
        None
    }

    pub fn cursor_line_idx(&self, view_id: ViewId, cursor_index: usize) -> usize {
        self.rope
            .byte_to_line(self.views[view_id].cursors[cursor_index].position)
    }

    pub fn anchor_line_idx(&self, view_id: ViewId, cursor_index: usize) -> usize {
        self.rope
            .byte_to_line(self.views[view_id].cursors[cursor_index].anchor)
    }

    pub fn cursor_byte_pos(&self, view_id: ViewId, cursor_index: usize) -> (usize, usize) {
        let current_line = self.cursor_line_idx(view_id, cursor_index);
        let start_of_line = self.rope.line_to_byte(current_line);
        let column = self.views[view_id].cursors[cursor_index].position - start_of_line;

        (column, current_line)
    }

    pub fn anchor_byte_pos(&self, view_id: ViewId, cursor_index: usize) -> (usize, usize) {
        let current_line = self.anchor_line_idx(view_id, cursor_index);
        let start_of_line = self.rope.line_to_byte(current_line);
        let column = self.views[view_id].cursors[cursor_index].anchor - start_of_line;

        (column, current_line)
    }

    pub fn cursor_grapheme_column(&self, view_id: ViewId, cursor_index: usize) -> usize {
        let (column_idx, line_idx) = self.cursor_byte_pos(view_id, cursor_index);
        let line = self.rope.line(line_idx);
        let start = line.byte_slice(..column_idx);
        start.width(0)
    }

    pub fn anchor_grapheme_column(&self, view_id: ViewId, cursor_index: usize) -> usize {
        let (column_idx, line_idx) = self.anchor_byte_pos(view_id, cursor_index);
        let line = self.rope.line(line_idx);
        let start = line.byte_slice(..column_idx);
        start.width(0)
    }

    pub fn next_line_end(&self, byte_idx: usize) -> usize {
        let line_idx = self.rope.byte_to_line(byte_idx);
        let start_byte = self.rope.line_to_byte(line_idx);
        let line_len = self.rope.line_without_line_ending(line_idx).len_bytes();
        start_byte + line_len
    }

    pub fn update_affinity(&mut self, view_id: ViewId) {
        for i in 0..self.views[view_id].cursors.len() {
            self.views[view_id].cursors[i].affinity = self.cursor_grapheme_column(view_id, i);
        }
    }

    pub fn vertical_scroll(&mut self, view_id: ViewId, distance: f64) {
        let len_lines = self.len_lines() as f64;
        self.views[view_id].line_pos =
            (self.views[view_id].line_pos + distance).clamp(0.0, len_lines - 1.0);
    }

    pub fn vertical_scroll_to(&mut self, view_id: ViewId, position: f64) {
        let len_lines = self.len_lines() as f64;
        self.views[view_id].line_pos = position.clamp(0.0, len_lines - 1.0);
    }

    pub fn horizontal_scroll(&mut self, view_id: ViewId, distance: f64) {
        self.views[view_id].col_pos =
            (self.views[view_id].col_pos + distance).clamp(0.0, usize::MAX as f64 - 1.0);
    }

    pub fn horizontal_scroll_to(&mut self, view_id: ViewId, position: f64) {
        self.views[view_id].col_pos = position.max(0.0);
    }

    pub fn page_up(&mut self, view_id: ViewId) {
        let distance = -(self.views[view_id].view_lines as f64);
        let len_lines = self.len_lines() as f64;
        self.views[view_id].line_pos =
            (self.views[view_id].line_pos + distance).clamp(0.0, len_lines - 1.0);
        let clamp_cursor = self.views[view_id].clamp_cursor;
        self.views[view_id].clamp_cursor = false;
        self.move_up(view_id, false, false, distance.abs() as usize);
        self.views[view_id].clamp_cursor = clamp_cursor;
    }

    pub fn page_down(&mut self, view_id: ViewId) {
        let distance = self.views[view_id].view_lines as f64;
        let len_lines = self.len_lines() as f64;
        self.views[view_id].line_pos =
            (self.views[view_id].line_pos + distance).clamp(0.0, len_lines - 1.0);
        let clamp_cursor = self.views[view_id].clamp_cursor;
        self.views[view_id].clamp_cursor = false;
        self.move_down(view_id, false, false, distance.abs() as usize);
        self.views[view_id].clamp_cursor = clamp_cursor;
    }

    pub fn move_right_char(&mut self, view_id: ViewId, expand_selection: bool) {
        self.history.finish();
        for i in 0..self.views[view_id].cursors.len() {
            if !self.views[view_id].cursors[i].has_selection() || expand_selection {
                let new_idx = self
                    .rope
                    .next_grapheme_boundary_byte(self.views[view_id].cursors[i].position);
                self.views[view_id].cursors[i].position = new_idx;
            }

            if !expand_selection {
                if self.views[view_id].cursors[i].anchor > self.views[view_id].cursors[i].position {
                    self.views[view_id].cursors[i].position = self.views[view_id].cursors[i].anchor;
                } else {
                    self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;
                }
            }
        }

        self.views[view_id].coalesce_cursors();
        self.update_affinity(view_id);
        self.history.finish();

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.hide_completers();
    }

    pub fn move_left_char(&mut self, view_id: ViewId, expand_selection: bool) {
        self.history.finish();
        for i in 0..self.views[view_id].cursors.len() {
            if !self.views[view_id].cursors[i].has_selection() || expand_selection {
                let new_idx = self
                    .rope
                    .prev_grapheme_boundary_byte(self.views[view_id].cursors[i].position);
                self.views[view_id].cursors[i].position = new_idx;
            }

            if !expand_selection {
                if self.views[view_id].cursors[i].anchor < self.views[view_id].cursors[i].position {
                    self.views[view_id].cursors[i].position = self.views[view_id].cursors[i].anchor;
                } else {
                    self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;
                }
            }
        }

        self.views[view_id].coalesce_cursors();
        self.update_affinity(view_id);
        self.history.finish();

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.hide_completers();
    }

    pub fn move_down(
        &mut self,
        view_id: ViewId,
        expand_selection: bool,
        create_cursor: bool,
        distance: usize,
    ) {
        self.history.finish();
        if !self.simple && self.views[view_id].completer.can_complete() {
            self.views[view_id].completer.next();
            return;
        }

        let cursors_len = self.views[view_id].cursors.len();
        for i in 0..cursors_len {
            let (column_idx, line_idx) = self.cursor_byte_pos(view_id, i);
            let new_line_idx = (line_idx + distance).min(self.rope.len_lines().saturating_sub(1));
            if line_idx == new_line_idx {
                if !expand_selection {
                    self.views[view_id].cursors[i] = self.views[view_id].cursors[i].collapse();
                }
                continue;
            }

            let view: &mut View = &mut self.views[view_id];
            let before_cursor = self
                .rope
                .line_without_line_ending(line_idx)
                .byte_slice(..column_idx)
                .width(0)
                .max(view.cursors[i].affinity);
            let next_line = self.rope.line_without_line_ending(new_line_idx);
            let next_width = next_line.width(0);
            let next_line_start = self.rope.line_to_byte(new_line_idx);

            let new_cursor_pos = if next_width < before_cursor {
                next_line_start + next_line.len_bytes()
            } else {
                let mut width = 0;
                let mut byte_idx = 0;
                for grapeheme in next_line.graphemes() {
                    if width >= before_cursor {
                        break;
                    }
                    width += grapeheme.width(width);
                    byte_idx += grapeheme.len_bytes();
                }
                next_line_start + byte_idx
            };

            if create_cursor {
                view.cursors.push(Cursor {
                    anchor: new_cursor_pos,
                    position: new_cursor_pos,
                    affinity: view.cursors[i].affinity,
                });
            } else {
                view.cursors[i].position = new_cursor_pos;
                if !expand_selection {
                    view.cursors[i].anchor = view.cursors[i].position;
                }
            }
        }

        self.views[view_id].coalesce_cursors();
        self.history.finish();

        if self.views[view_id].clamp_cursor {
            if create_cursor {
                self.scroll_cursor_into_view(view_id, self.views[view_id].cursors.len() - 1);
            } else {
                self.scroll_main_cursor_into_view(view_id);
            }
        }
    }

    pub fn move_up(
        &mut self,
        view_id: ViewId,
        expand_selection: bool,
        create_cursor: bool,
        distance: usize,
    ) {
        self.history.finish();
        if !self.simple && self.views[view_id].completer.can_complete() {
            self.views[view_id].completer.prev();
            return;
        }

        for i in 0..self.views[view_id].cursors.len() {
            let (column_idx, line_idx) = self.cursor_byte_pos(view_id, i);
            if line_idx == 0 {
                if !expand_selection {
                    self.views[view_id].cursors[i] = self.views[view_id].cursors[i].collapse();
                }
                continue;
            }

            let new_line_idx = line_idx.saturating_sub(distance);

            let view: &mut View = &mut self.views[view_id];
            let before_cursor = self
                .rope
                .line_without_line_ending(line_idx)
                .byte_slice(..column_idx)
                .width(0)
                .max(view.cursors[i].affinity);
            let next_line = self.rope.line_without_line_ending(new_line_idx);
            let next_width = next_line.width(0);
            let next_line_start = self.rope.line_to_byte(new_line_idx);

            let new_cursor_pos = if next_width < before_cursor {
                next_line_start + next_line.len_bytes()
            } else {
                let mut width = 0;
                let mut byte_idx = 0;
                for grapeheme in next_line.graphemes() {
                    if width >= before_cursor {
                        break;
                    }
                    width += grapeheme.width(width);
                    byte_idx += grapeheme.len_bytes();
                }
                next_line_start + byte_idx
            };

            if create_cursor {
                view.cursors.push(Cursor {
                    anchor: new_cursor_pos,
                    position: new_cursor_pos,
                    affinity: view.cursors[i].affinity,
                });
            } else {
                view.cursors[i].position = new_cursor_pos;
                if !expand_selection {
                    view.cursors[i].anchor = view.cursors[i].position;
                }
            }
        }

        self.views[view_id].coalesce_cursors();
        self.history.finish();

        if self.views[view_id].clamp_cursor {
            if create_cursor {
                self.scroll_cursor_into_view(view_id, self.views[view_id].cursors.len() - 1);
            } else {
                self.scroll_main_cursor_into_view(view_id);
            }
        }
    }

    fn select_word_raw(&mut self, view_id: ViewId, cursor_idx: usize) {
        let mut start_byte_idx = self.views[view_id].cursors[cursor_idx].position;
        loop {
            let new_idx = self.rope.prev_grapheme_boundary_byte(start_byte_idx);
            let grapheme = self.rope.byte_slice(new_idx..start_byte_idx);
            if new_idx == start_byte_idx || !grapheme.is_word_char() {
                break;
            }
            start_byte_idx = new_idx;
        }

        let mut end_byte_idx = self.views[view_id].cursors[cursor_idx].position;
        loop {
            let new_idx = self.rope.next_grapheme_boundary_byte(end_byte_idx);
            let grapheme = self.rope.byte_slice(end_byte_idx..new_idx);
            if new_idx == end_byte_idx || !grapheme.is_word_char() {
                break;
            }
            end_byte_idx = new_idx;
        }

        self.views[view_id].cursors[cursor_idx].position = end_byte_idx;
        self.views[view_id].cursors[cursor_idx].anchor = start_byte_idx;
    }

    pub fn select_word(&mut self, view_id: ViewId, match_whole_word: bool) {
        self.history.finish();
        self.views[view_id].coalesce_cursors();
        let has_selection = self.views[view_id]
            .cursors
            .iter()
            .all(|cursor| cursor.has_selection());

        if has_selection {
            let mut last_cursor = Cursor {
                position: 0,
                anchor: 0,
                affinity: 0,
            };
            for cursor in &*self.views[view_id].cursors {
                if cursor.position.max(cursor.anchor) > last_cursor.position.max(last_cursor.anchor)
                {
                    last_cursor = *cursor;
                }
            }

            let mut new_cursor = None;
            let mut clear_last_selection = false;

            let selection_is_whole_word = {
                let cursor = self.views[view_id].cursors[0];
                self.rope.is_whole_word(cursor.start(), cursor.end())
            };

            let search_start = last_cursor.position.max(last_cursor.anchor);
            if let Some(m) = {
                search_rope(
                    self.rope.byte_slice(search_start..),
                    self.get_selection(view_id, 0).to_string(),
                    SearchOptions {
                        case_insensitive: false,
                        stop_at_first: true,
                        match_whole_word: selection_is_whole_word && match_whole_word,
                    },
                )
                .into_iter()
                .next()
            } {
                new_cursor = Some(Cursor {
                    anchor: m.start_byte + search_start,
                    position: m.end_byte + search_start,
                    affinity: 0,
                });
                clear_last_selection = true;
            } else if let Some(cursor) = self.views[view_id]
                .last_word_selected
                .and_then(|cursor_idx| self.views[view_id].cursors.get(cursor_idx))
            {
                let search_start = cursor.end();
                let m = search_rope(
                    self.rope.byte_slice(search_start..),
                    self.get_selection(view_id, 0).to_string(),
                    SearchOptions {
                        case_insensitive: false,
                        stop_at_first: true,
                        match_whole_word: selection_is_whole_word,
                    },
                )
                .into_iter()
                .next();
                if let Some(m) = m {
                    new_cursor = Some(Cursor {
                        anchor: m.start_byte + search_start,
                        position: m.end_byte + search_start,
                        affinity: 0,
                    });
                }
            } else {
                let m = search_rope(
                    self.rope.byte_slice(..),
                    self.get_selection(view_id, 0).to_string(),
                    SearchOptions {
                        case_insensitive: false,
                        stop_at_first: true,
                        match_whole_word: selection_is_whole_word,
                    },
                )
                .into_iter()
                .next();
                if let Some(m) = m {
                    new_cursor = Some(Cursor {
                        anchor: m.start_byte,
                        position: m.end_byte,
                        affinity: 0,
                    });
                }
            }

            if let Some(cursor) = new_cursor.filter(|&cursor| {
                !self.views[view_id]
                    .cursors
                    .iter()
                    .any(|c| c.start() == cursor.start() && c.end() == cursor.end())
            }) {
                self.views[view_id].cursors.push(cursor);
                self.center_on_cursor(view_id, self.views[view_id].cursors.len() - 1);
                if clear_last_selection {
                    self.views[view_id].last_word_selected = None;
                } else {
                    self.views[view_id].last_word_selected =
                        Some(self.views[view_id].cursors.len() - 1);
                }
            } else {
                self.center_on_cursor(view_id, 0);
            }
        } else {
            for i in 0..self.views[view_id].cursors.len() {
                self.select_word_raw(view_id, i);
            }
        }

        self.views[view_id].coalesce_cursors();
        self.update_affinity(view_id);
        self.history.finish();
        self.hide_completers();
    }

    pub fn select_all_matching(&mut self, view_id: ViewId) {
        self.history.finish();
        self.views[view_id].cursors.clear();

        if !self.views[view_id].cursors.first().has_selection() {
            self.select_word_raw(view_id, 0);
        }

        let selection_is_whole_word = {
            let cursor = self.views[view_id].cursors[0];
            self.rope.is_whole_word(cursor.start(), cursor.end())
        };

        let term = self.get_selection(view_id, 0).to_string();

        for m in search_rope(
            self.rope.byte_slice(..),
            term,
            SearchOptions {
                case_insensitive: false,
                stop_at_first: false,
                match_whole_word: selection_is_whole_word,
            },
        ) {
            self.views[view_id].cursors.push(Cursor {
                anchor: m.start_byte,
                position: m.end_byte,
                affinity: 0,
            });
        }

        self.views[view_id].coalesce_cursors();
        self.update_affinity(view_id);
        self.history.finish();
        self.hide_completers();
    }

    fn next_word_end(&self, view_id: ViewId, cursor_index: usize, greedy: bool) -> usize {
        let view = &self.views[view_id];
        let mut current_idx = view.cursors[cursor_index].position;
        let mut skipping = Skipping::None;
        loop {
            let new_idx = self.rope.next_grapheme_boundary_byte(current_idx);
            if new_idx == current_idx {
                break;
            }

            let grapheme = self.rope.byte_slice(current_idx..new_idx);
            match skipping {
                Skipping::Whitespace => {
                    skipping = if grapheme.is_word_char() {
                        if greedy {
                            Skipping::WordChar
                        } else {
                            break;
                        }
                    } else if grapheme.is_whitespace() {
                        if grapheme.get_line_ending().is_some() {
                            break;
                        }
                        Skipping::Whitespace
                    } else if greedy {
                        Skipping::Other
                    } else {
                        break;
                    }
                }
                Skipping::WordChar => {
                    if !grapheme.is_word_char() {
                        break;
                    }
                }
                Skipping::Other => {
                    if grapheme.is_whitespace() || grapheme.is_word_char() {
                        break;
                    }
                }
                Skipping::None => {
                    skipping = if grapheme.is_whitespace() {
                        Skipping::Whitespace
                    } else if grapheme.is_word_char() {
                        Skipping::WordChar
                    } else {
                        Skipping::Other
                    };
                }
            }
            current_idx = new_idx;
        }
        current_idx
    }

    fn prev_word_start(&self, view_id: ViewId, cursor_index: usize, greedy: bool) -> usize {
        let view = &self.views[view_id];
        let mut current_idx = view.cursors[cursor_index].position;
        let mut skipping = Skipping::None;
        loop {
            let new_idx = self.rope.prev_grapheme_boundary_byte(current_idx);
            if new_idx == current_idx {
                break;
            }

            let grapheme = self.rope.byte_slice(new_idx..current_idx);
            match skipping {
                Skipping::Whitespace => {
                    skipping = if grapheme.is_word_char() {
                        if greedy {
                            Skipping::WordChar
                        } else {
                            break;
                        }
                    } else if grapheme.is_whitespace() {
                        if grapheme.get_line_ending().is_some() {
                            break;
                        }
                        Skipping::Whitespace
                    } else if greedy {
                        Skipping::Other
                    } else {
                        break;
                    }
                }
                Skipping::WordChar => {
                    if !grapheme.is_word_char() {
                        break;
                    }
                }
                Skipping::Other => {
                    if grapheme.is_whitespace() || grapheme.is_word_char() {
                        break;
                    }
                }
                Skipping::None => {
                    skipping = if grapheme.is_whitespace() {
                        Skipping::Whitespace
                    } else if grapheme.is_word_char() {
                        Skipping::WordChar
                    } else {
                        Skipping::Other
                    };
                }
            }
            current_idx = new_idx;
        }
        current_idx
    }

    pub fn move_right_word(&mut self, view_id: ViewId, expand_selection: bool) {
        self.history.finish();
        for i in 0..self.views[view_id].cursors.len() {
            if !self.views[view_id].cursors[i].has_selection() || expand_selection {
                let next_word = self.next_word_end(view_id, i, true);
                self.views[view_id].cursors[i].position = next_word;
            }

            if !expand_selection {
                self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;
            }
        }

        self.views[view_id].coalesce_cursors();
        self.update_affinity(view_id);
        self.history.finish();

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.hide_completers();
    }

    pub fn move_left_word(&mut self, view_id: ViewId, expand_selection: bool) {
        self.history.finish();
        for i in 0..self.views[view_id].cursors.len() {
            if !self.views[view_id].cursors[i].has_selection() || expand_selection {
                let prev_word = self.prev_word_start(view_id, i, true);
                self.views[view_id].cursors[i].position = prev_word;
            }

            if !expand_selection {
                self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;
            }
        }

        self.views[view_id].coalesce_cursors();
        self.update_affinity(view_id);
        self.history.finish();

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.hide_completers();
    }

    /// Move cursor to line. Line is indexed from 1
    pub fn goto(&mut self, view_id: ViewId, line: i64) {
        self.history.finish();
        self.views[view_id].cursors.clear();
        let line_idx = (self.rope.len_lines().saturating_sub(1) as i64)
            .min(line.saturating_sub(1))
            .max(0) as usize;

        self.set_cursor_pos(view_id, 0, 0, line_idx);
        self.set_anchor_pos(view_id, 0, 0, line_idx);
        if self.views[view_id].clamp_cursor {
            self.center_on_main_cursor(view_id);
        }
        self.history.finish();
        self.hide_completers();
    }

    fn home_raw(&mut self, view_id: ViewId, expand_selection: bool, stop_at_whitespace: bool) {
        for i in 0..self.views[view_id].cursors.len() {
            let (col, line_idx) = self.cursor_byte_pos(view_id, i);
            let line = self.rope.line_without_line_ending(line_idx);

            let mut byte_col = 0;
            if stop_at_whitespace {
                for grapheme in line.graphemes() {
                    if byte_col >= col {
                        byte_col = 0;
                        break;
                    }

                    if grapheme.chars().any(char::is_whitespace) {
                        byte_col += grapheme.len_bytes();
                    } else {
                        break;
                    }
                }
            }

            let byte = self.rope.line_to_byte(line_idx) + byte_col;
            self.views[view_id].cursors[i].position = byte;
            if !expand_selection {
                self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;
            }
        }
    }

    pub fn home(&mut self, view_id: ViewId, expand_selection: bool) {
        self.history.finish();
        self.home_raw(view_id, expand_selection, true);
        self.views[view_id].coalesce_cursors();
        self.update_affinity(view_id);
        self.history.finish();

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.hide_completers();
    }

    fn end_raw(&mut self, view_id: ViewId, expand_selection: bool) {
        for i in 0..self.views[view_id].cursors.len() {
            self.views[view_id].cursors[i].position =
                self.next_line_end(self.views[view_id].cursors[i].position);
            if !expand_selection {
                self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;
            }
        }
    }

    pub fn end(&mut self, view_id: ViewId, expand_selection: bool) {
        self.history.finish();
        self.end_raw(view_id, expand_selection);

        self.views[view_id].coalesce_cursors();
        self.update_affinity(view_id);
        self.history.finish();

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.hide_completers();
    }

    pub fn start(&mut self, view_id: ViewId, expand_selection: bool) {
        self.history.finish();
        self.views[view_id].cursors.clear();
        self.views[view_id].cursors.first_mut().position = 0;
        if !expand_selection {
            self.views[view_id].cursors.first_mut().anchor =
                self.views[view_id].cursors.first().position;
        }

        self.update_affinity(view_id);
        self.history.finish();

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.hide_completers();
    }

    pub fn eof(&mut self, view_id: ViewId, expand_selection: bool) {
        self.history.finish();
        self.views[view_id].cursors.clear();
        self.views[view_id].cursors.first_mut().position = self.rope.len_bytes();
        if !expand_selection {
            self.views[view_id].cursors.first_mut().anchor =
                self.views[view_id].cursors.first().position;
        }

        self.update_affinity(view_id);
        self.history.finish();

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.hide_completers();
    }

    /// `insert_text_raw` is a buffer internal function for inserting text without checks or validation
    fn insert_text_raw(
        &mut self,
        view_id: ViewId,
        cursor_index: usize,
        text: &str,
        auto_indent: bool,
        surround: bool,
    ) -> bool {
        fn get_pair_char(s: &str) -> Option<&str> {
            Some(match s {
                "{" => "}",
                "[" => "]",
                "(" => ")",
                "'" => "'",
                "\"" => "\"",
                "`" => "`",
                "<" => ">",
                _ => return None,
            })
        }

        let text_as_rope = Rope::from_str(text);

        let (inserted_bytes, finish) = if self.views[view_id].cursors[cursor_index].has_selection()
        {
            let start_byte_idx = self.views[view_id].cursors[cursor_index].start();
            let end_byte_idx = self.views[view_id].cursors[cursor_index].end();
            if let (Some(pair), true) = (get_pair_char(text), surround) {
                self.history.insert(&mut self.rope, start_byte_idx, text);
                self.history.insert(&mut self.rope, end_byte_idx + 1, pair);
                self.views[view_id].cursors[cursor_index].position = end_byte_idx;
                self.views[view_id].cursors[cursor_index].anchor = end_byte_idx;
            } else {
                self.history
                    .replace(&mut self.rope, start_byte_idx..end_byte_idx, text);
                self.views[view_id].cursors[cursor_index].position =
                    self.views[view_id].cursors[cursor_index].start();
                self.views[view_id].cursors[cursor_index].anchor =
                    self.views[view_id].cursors[cursor_index].position;
            }
            (text.len(), true)
        } else if auto_indent && text_as_rope.len_lines() > 1 {
            let indent =
                self.guess_indent(self.views[view_id].cursors[cursor_index].position, true);
            let min_indent_width = Rope::from_str(&indent).width(0);

            let mut smallest_indent_width = usize::MAX;
            for line in text_as_rope.lines() {
                if line.is_whitespace() {
                    continue;
                }
                let text_start_col = line.get_text_start_col(0);
                smallest_indent_width = smallest_indent_width.min(text_start_col);
            }

            let current_line = self.rope.line(
                self.rope
                    .byte_to_line(self.views[view_id].cursors[cursor_index].position),
            );
            let current_line_is_whitespace = current_line.is_whitespace();
            let current_line_text_start = current_line.get_text_start_col(0);

            let mut input = String::new();
            let mut first = true;
            for line in text_as_rope.lines() {
                let line_text_start_col = line.get_text_start_col(0);
                let extra_indent_width = line_text_start_col.saturating_sub(smallest_indent_width);
                let string = line.to_string();
                let trimmed = if line.is_whitespace() {
                    string.as_str()
                } else {
                    string.trim_start()
                };

                let total_indent_width = min_indent_width + extra_indent_width;
                if first {
                    if !line.is_whitespace() && current_line_is_whitespace {
                        input.push_str(&self.indent.from_width(
                            total_indent_width.saturating_sub(current_line_text_start),
                        ));
                    }
                    first = false;
                } else {
                    input.push_str(&self.indent.from_width(total_indent_width));
                }

                input.push_str(trimmed);
            }

            self.history.insert(
                &mut self.rope,
                self.views[view_id].cursors[cursor_index].position,
                &input,
            );
            /*if let Some(pair) = get_pair_char(text) {
                self.history
                    .insert(&mut self.rope, self.cursors[cursor_index].position + text.len(), pair);
            }*/
            (input.len(), false)
        } else {
            self.history.insert(
                &mut self.rope,
                self.views[view_id].cursors[cursor_index].position,
                text,
            );
            /*if let Some(pair) = get_pair_char(text) {
                self.history
                    .insert(&mut self.rope, self.cursors[cursor_index].position + text.len(), pair);
            }*/
            (text.len(), false)
        };

        self.views[view_id].cursors[cursor_index].position += inserted_bytes;
        self.views[view_id].cursors[cursor_index].anchor =
            self.views[view_id].cursors[cursor_index].position;
        finish
    }

    pub fn insert_text(&mut self, view_id: ViewId, text: &str, auto_indent: bool) {
        if text.is_empty() {
            return;
        }

        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);
        let mut history_finish = false;

        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();
            history_finish |= self.insert_text_raw(view_id, i, text, auto_indent, true);

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }

        self.update_affinity(view_id);
        self.mark_dirty();
        self.ensure_every_cursor_is_valid();

        if history_finish {
            self.history.finish();
        }
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::Insert);
    }

    pub fn enter(&mut self, view_id: ViewId) {
        if self.views[view_id].completer.can_complete() && !self.simple {
            self.do_completion(view_id);
            return;
        }
        self.insert_text(view_id, "\n", true);
    }

    pub fn backspace(&mut self, view_id: ViewId) {
        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);

        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            let line_idx = self.cursor_line_idx(view_id, i);
            let line_start_byte_idx = self.rope.line_to_byte(line_idx);
            let line_byte = self.views[view_id].cursors[i].position - line_start_byte_idx;

            let (start_byte_idx, end_byte_idx) = if !self.views[view_id].cursors[i].has_selection()
                && line_byte <= self.rope.get_text_start_byte(line_idx)
                && line_byte != 0
            {
                // TODO this might do something weird if multiple cursor are on the same line deleting the same indentation
                let line_start: RopeSlice<'_> = self
                    .rope
                    .byte_slice(line_start_byte_idx..self.views[view_id].cursors[i].position);
                let total_width = line_start.width(0);
                let indent_width = self.indent.width();
                let mut diff_width = total_width % indent_width;
                if diff_width == 0 {
                    diff_width = indent_width;
                }
                let mut byte_idx = line_start_byte_idx;
                loop {
                    let width = self.rope.byte_slice(line_start_byte_idx..byte_idx).width(0);
                    if total_width - width <= diff_width {
                        break;
                    }
                    byte_idx = self.rope.next_grapheme_boundary_byte(byte_idx);
                }
                (byte_idx, self.views[view_id].cursors[i].position)
            } else if !self.views[view_id].cursors[i].has_selection() {
                let start_byte_idx = self
                    .rope
                    .prev_grapheme_boundary_byte(self.views[view_id].cursors[i].position);

                //let start_byte = self.rope.get_byte(start_byte_idx);
                //let end_byte = self.rope.get_byte(start_byte_idx + 1);
                let end_byte_idx = self.views[view_id].cursors[i].position;

                // Remove pair
                /*
                let end_byte_idx = match (start_byte, end_byte) {
                    (Some(b'{'), Some(b'}')) => self.cursors[i].position + 1,
                    (Some(b'['), Some(b']')) => self.cursors[i].position + 1,
                    (Some(b'('), Some(b')')) => self.cursors[i].position + 1,
                    (Some(b'\''), Some(b'\'')) => self.cursors[i].position + 1,
                    (Some(b'"'), Some(b'"')) => self.cursors[i].position + 1,
                    _ => self.cursors[i].position,
                };*/

                (start_byte_idx, end_byte_idx)
            } else {
                let start_byte_idx = self.views[view_id].cursors[i].start();
                let end_byte_idx = self.views[view_id].cursors[i].end();
                (start_byte_idx, end_byte_idx)
            };

            self.history
                .remove(&mut self.rope, start_byte_idx..end_byte_idx);

            self.views[view_id].cursors[i].position = start_byte_idx;
            self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;

            if start_byte_idx != end_byte_idx {
                self.mark_dirty();
            }

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        self.views[view_id].coalesce_cursors();
        self.update_affinity(view_id);
        self.ensure_every_cursor_is_valid();

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::None);
    }

    pub fn backspace_word(&mut self, view_id: ViewId) {
        // TODO make this handle cursor being in the same word
        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            let (start_byte, end_byte) = if self.views[view_id].cursors[i].has_selection() {
                let cursor = self.views[view_id].cursors[i];
                (cursor.start(), cursor.end())
            } else {
                let prev_word = self.prev_word_start(view_id, i, false);
                (prev_word, self.views[view_id].cursors[i].position)
            };

            self.history.remove(&mut self.rope, start_byte..end_byte);
            if start_byte != end_byte {
                self.mark_dirty();
                self.ensure_every_cursor_is_valid();
            }

            self.views[view_id].cursors[i].position = start_byte;
            self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        self.update_affinity(view_id);

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::None);
    }

    pub fn backspace_to_start_of_line(&mut self, view_id: ViewId) {
        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            let (start_byte, end_byte) = if self.views[view_id].cursors[i].has_selection() {
                let cursor = self.views[view_id].cursors[i];
                (cursor.start(), cursor.end())
            } else {
                let start_of_line = self.rope.line_to_byte(
                    self.rope
                        .byte_to_line(self.views[view_id].cursors[i].position),
                );
                (start_of_line, self.views[view_id].cursors[i].position)
            };

            self.history.remove(&mut self.rope, start_byte..end_byte);
            if start_byte != end_byte {
                self.mark_dirty();
                self.ensure_every_cursor_is_valid();
            }

            self.views[view_id].cursors[i].position = start_byte;
            self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        self.update_affinity(view_id);

        if self.views[view_id].clamp_cursor {
            self.center_on_main_cursor(view_id);
        }
        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::None);
    }

    pub fn delete(&mut self, view_id: ViewId) {
        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);

        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            let (start_byte_idx, end_byte_idx) = if !self.views[view_id].cursors[i].has_selection()
            {
                let end_byte_idx = self
                    .rope
                    .next_grapheme_boundary_byte(self.views[view_id].cursors[i].position);
                (self.views[view_id].cursors[i].position, end_byte_idx)
            } else {
                let start_byte_idx = self.views[view_id].cursors[i].start();
                let end_byte_idx = self.views[view_id].cursors[i].end();
                (start_byte_idx, end_byte_idx)
            };

            self.history
                .remove(&mut self.rope, start_byte_idx..end_byte_idx);

            self.views[view_id].cursors[i].position = start_byte_idx;
            self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;

            if start_byte_idx != end_byte_idx {
                self.mark_dirty();
            }

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        self.ensure_every_cursor_is_valid();
        self.update_affinity(view_id);

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }

        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::None);
    }

    pub fn delete_word(&mut self, view_id: ViewId) {
        // TODO make this handle cursor being in the same word
        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            let (start_byte, end_byte) = if self.views[view_id].cursors[i].has_selection() {
                let cursor = self.views[view_id].cursors[i];
                (cursor.start(), cursor.end())
            } else {
                let next_word_end = self.next_word_end(view_id, i, false);
                (self.views[view_id].cursors[i].position, next_word_end)
            };

            self.history.remove(&mut self.rope, start_byte..end_byte);
            if start_byte != end_byte {
                self.mark_dirty();
                self.ensure_every_cursor_is_valid();
            }

            self.views[view_id].cursors[i].position = start_byte;
            self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        self.update_affinity(view_id);

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::None);
    }

    pub fn delete_to_end_of_line(&mut self, view_id: ViewId) {
        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            let (start_byte, end_byte) = if self.views[view_id].cursors[i].has_selection() {
                let cursor = self.views[view_id].cursors[i];
                (cursor.start(), cursor.end())
            } else {
                let next_word_end = self.next_line_end(self.views[view_id].cursors[i].position);
                (self.views[view_id].cursors[i].position, next_word_end)
            };

            self.history.remove(&mut self.rope, start_byte..end_byte);
            if start_byte != end_byte {
                self.mark_dirty();
                self.ensure_every_cursor_is_valid();
            }

            self.views[view_id].cursors[i].position = start_byte;
            self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        self.update_affinity(view_id);

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::None);
    }

    pub fn move_line(&mut self, view_id: ViewId, dir: LineMoveDir) {
        self.views[view_id].coalesce_cursors();
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        let cursors = self.get_cursors_sorted(view_id);
        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            let len_lines = self.rope.len_lines();
            let (cursor_col, cursor_line_idx) = self.cursor_byte_pos(view_id, i);
            let (anchor_col, anchor_line_idx) = self.anchor_byte_pos(view_id, i);

            let cursor_byte_idx_in_line =
                self.views[view_id].cursors[i].position - self.rope.line_to_byte(cursor_line_idx);
            let anchor_byte_idx_in_line =
                self.views[view_id].cursors[i].anchor - self.rope.line_to_byte(anchor_line_idx);

            let start_line_idx = cursor_line_idx.min(anchor_line_idx);
            let mut end_line_idx = cursor_line_idx.max(anchor_line_idx);

            let end_col = if self.views[view_id].cursors[i].position
                > self.views[view_id].cursors[i].anchor
            {
                cursor_col
            } else {
                anchor_col
            };
            if end_col == 0 && start_line_idx < end_line_idx {
                end_line_idx -= 1;
            }

            if (end_line_idx + 1 >= self.len_lines() && dir == LineMoveDir::Down)
                || (start_line_idx == 0 && dir == LineMoveDir::Up)
            {
                return;
            }

            let old_line_idx = self
                .rope
                .byte_to_line(self.views[view_id].cursors[i].start());
            let offset = match dir {
                LineMoveDir::Up => -1,
                LineMoveDir::Down => 1,
            };
            let new_line_idx = (old_line_idx as i64 + offset) as usize;

            let start_byte_idx = self.rope.line_to_byte(start_line_idx);
            let end_byte_idx = self.rope.end_of_line_byte(end_line_idx);

            let mut removed = self
                .rope
                .byte_slice(start_byte_idx..end_byte_idx)
                .to_string();

            if RopeSlice::from(removed.as_str())
                .get_line_ending()
                .is_none()
            {
                removed.push('\n');
            }

            self.history
                .remove(&mut self.rope, start_byte_idx..end_byte_idx);
            let end_idx = self.rope.len_bytes();
            self.history.insert(&mut self.rope, end_idx, "\n");

            let new_line_start_byte_idx = self.rope.line_to_byte(new_line_idx);
            self.history
                .insert(&mut self.rope, new_line_start_byte_idx, &removed);

            while len_lines < self.rope.len_lines() && self.rope.get_line_ending().is_some() {
                let start = self
                    .rope
                    .char_to_byte(rope_end_without_line_ending(&self.rope.slice(..)));
                let end = self.rope.len_bytes();
                self.history.remove(&mut self.rope, start..end);
            }

            let new_cursor_line_idx = (cursor_line_idx as i64 + offset) as usize;
            let new_anchor_line_idx = (anchor_line_idx as i64 + offset) as usize;

            self.views[view_id].cursors[i].position =
                self.rope.line_to_byte(new_cursor_line_idx) + cursor_byte_idx_in_line;
            self.views[view_id].cursors[i].anchor =
                self.rope.line_to_byte(new_anchor_line_idx) + anchor_byte_idx_in_line;

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        self.update_affinity(view_id);
        self.mark_dirty();
        self.ensure_every_cursor_is_valid();

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::None);
    }

    pub fn tab_or_indent(&mut self, view_id: ViewId, back: bool) {
        if self.views[view_id].completer.can_complete() && !self.simple {
            self.do_completion(view_id);
            return;
        }

        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            if !self.views[view_id].cursors[i].has_selection() && !back {
                let cursor = self.views[view_id].cursors[i];
                let line = self.rope.line(self.rope.byte_to_line(cursor.position));
                if line.is_whitespace() {
                    let indent_width =
                        Rope::from_str(&self.guess_indent(cursor.position, false)).width(0);
                    if self.cursor_grapheme_column(view_id, i) >= indent_width {
                        let col = self.cursor_grapheme_column(view_id, i);
                        // Insert single indent
                        self.insert_text_raw(
                            view_id,
                            i,
                            &self.indent.to_next_ident(col),
                            false,
                            false,
                        );
                    } else {
                        // Auto indent until we reach the estimated indent level
                        while self.cursor_grapheme_column(view_id, i) < indent_width {
                            let col = self.cursor_grapheme_column(view_id, i);
                            self.insert_text_raw(
                                view_id,
                                i,
                                &self.indent.to_next_ident(col),
                                false,
                                false,
                            );
                        }
                    }
                } else {
                    let col = self.cursor_grapheme_column(view_id, i);
                    self.insert_text_raw(view_id, i, &self.indent.to_next_ident(col), true, false);
                }
            } else {
                // TODO optimize for larger files
                let cursor_col = self.cursor_grapheme_column(view_id, i);
                let anchor_col = self.anchor_grapheme_column(view_id, i);
                let cursor_line_idx = self.cursor_line_idx(view_id, i);
                let anchor_line_idx = self.anchor_line_idx(view_id, i);

                let start = self
                    .rope
                    .byte_to_line(self.views[view_id].cursors[i].start());
                let end = self.rope.byte_to_line(self.views[view_id].cursors[i].end());

                let last_line_at_start = self.views[view_id].cursors[i]
                    .position
                    .max(self.views[view_id].cursors[i].anchor)
                    == self.rope.line_to_byte(end);

                let tab_direction = match back {
                    true => -1,
                    false => 1,
                };

                for line_idx in start..=end {
                    let line = self.rope.line_without_line_ending(line_idx);
                    let line_start_byte_idx = self.rope.line_to_byte(line_idx);
                    let text_start_byte = self.rope.get_text_start_byte(line_idx);
                    let text_start_col = self.rope.get_text_start_col(line_idx);

                    let diff: i64 = 'm: {
                        if line_idx == end && last_line_at_start {
                            break 'm 0;
                        }

                        let current_indent = line.byte_slice(..text_start_byte);
                        let current_indent_width = current_indent.width(0);
                        let indent_width = self.indent.width();

                        let new_number_of_indent =
                            ((current_indent_width as i64 / indent_width as i64) + tab_direction)
                                .max(0) as usize;
                        let new_start_of_line =
                            self.indent.to_next_ident(0).repeat(new_number_of_indent);

                        let start_byte_idx = line_start_byte_idx;
                        let end_byte_idx = line_start_byte_idx + text_start_byte;

                        self.history.replace(
                            &mut self.rope,
                            start_byte_idx..end_byte_idx,
                            &new_start_of_line,
                        );

                        new_number_of_indent as i64 * indent_width as i64
                            - current_indent_width as i64
                    };

                    if line_idx == cursor_line_idx {
                        self.views[view_id].cursors[i].position =
                            self.rope.line_to_byte(cursor_line_idx);
                        if cursor_col < text_start_col || cursor_col == 0 {
                            self.set_cursor_col(view_id, i, cursor_col);
                        } else {
                            self.set_cursor_col(view_id, i, (cursor_col as i64 + diff) as usize);
                        }
                    }

                    if line_idx == anchor_line_idx {
                        self.views[view_id].cursors[i].anchor =
                            self.rope.line_to_byte(anchor_line_idx);
                        if anchor_col < text_start_col || anchor_col == 0 {
                            self.set_anchor_col(view_id, i, anchor_col);
                        } else {
                            self.set_anchor_col(view_id, i, (anchor_col as i64 + diff) as usize);
                        }
                    }
                }
            }

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        self.update_affinity(view_id);
        self.mark_dirty();
        self.ensure_every_cursor_is_valid();

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.hide_completers();
    }

    fn comment_line(&mut self, view_id: ViewId, line_idx: usize, cursor_idx: usize) {
        // TODO: add preferred start column
        let arena = ferrite_ctx::Ctx::arena();
        let Some(comment_token) = self.line_comment_tokens.first() else {
            return;
        };
        let comment_token = ferrite_ctx::format!(in &*arena, "{} ", comment_token);

        let start_of_line_byte_idx = self.rope.line_to_byte(line_idx);
        let line = self.rope.line(line_idx);
        let line_without_start_whitespace = line.trim_start_whitespace();
        let start_of_line_white_space_bytes =
            line.len_bytes() - line_without_start_whitespace.len_bytes();

        self.history.insert(
            &mut self.rope,
            start_of_line_byte_idx + start_of_line_white_space_bytes,
            &*comment_token,
        );
        let cursor = &mut self.views[view_id].cursors[cursor_idx];
        *cursor = cursor.move_end(comment_token.len() as i64);
        if cursor.start() > start_of_line_byte_idx {
            *cursor = cursor.move_start(comment_token.len() as i64);
        }
    }

    pub fn comment(&mut self, view_id: ViewId) {
        let arena = ferrite_ctx::Ctx::arena();

        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        let mut commented_lines = ArenaVec::new_in(&arena);

        for (cursor_loop_index, (cursor, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            let start_line = self.rope.byte_to_line(cursor.start());
            let end_line = self.rope.byte_to_line(cursor.end());

            let multiline = start_line != end_line;
            let skip_last_line = multiline && self.rope.line_to_byte(end_line) == cursor.end();

            let range = if skip_last_line {
                start_line..end_line
            } else {
                start_line..(end_line + 1)
            };

            for line_idx in range {
                if commented_lines.contains(&line_idx) {
                    continue;
                }

                self.comment_line(view_id, line_idx, i);

                commented_lines.push(line_idx);
            }

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        self.update_affinity(view_id);

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::None);
    }

    #[must_use]
    fn uncomment_line(&mut self, view_id: ViewId, line_idx: usize, cursor_idx: usize) -> bool {
        let start_of_line_byte_idx = self.rope.line_to_byte(line_idx);
        let line = self.rope.line(line_idx);
        let line_without_start_whitespace = line.trim_start_whitespace();
        let Some(comment_token) = self
            .line_comment_tokens
            .iter()
            .find(|comment_token| line_without_start_whitespace.starts_with(comment_token))
        else {
            return false;
        };

        let start_of_line_white_space_bytes =
            line.len_bytes() - line_without_start_whitespace.len_bytes();

        let start_remove = start_of_line_byte_idx + start_of_line_white_space_bytes;
        let mut end_remove = start_remove + comment_token.len();
        let after_remove = self.rope.byte_slice(end_remove..);
        let mut iter = after_remove.chars();
        let first = iter.next();
        let second = iter.next();
        if let Some(ch) = first
            && ch.is_whitespace()
            && let Some(second) = second
            && !second.is_whitespace()
        {
            end_remove += 1;
        }

        self.history
            .remove(&mut self.rope, start_remove..end_remove);
        let cursor = &mut self.views[view_id].cursors[cursor_idx];
        *cursor = cursor.move_end(-(comment_token.len() as i64));
        if cursor.start() > start_of_line_byte_idx {
            *cursor = cursor.move_start(-(comment_token.len() as i64));
        }
        true
    }

    pub fn uncomment(&mut self, view_id: ViewId) {
        let arena = ferrite_ctx::Ctx::arena();

        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        let mut commented_lines = ArenaVec::new_in(&arena);

        for (cursor_loop_index, (cursor, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            let start_line = self.rope.byte_to_line(cursor.start());
            let end_line = self.rope.byte_to_line(cursor.end());

            let multiline = start_line != end_line;
            let skip_last_line = multiline && self.rope.line_to_byte(end_line) == cursor.end();

            let range = if skip_last_line {
                start_line..end_line
            } else {
                start_line..(end_line + 1)
            };

            for line_idx in range {
                if commented_lines.contains(&line_idx) {
                    continue;
                }

                if !self.uncomment_line(view_id, line_idx, i) {
                    continue;
                }

                commented_lines.push(line_idx);
            }

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        self.update_affinity(view_id);

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::None);
    }

    pub fn toggle_comment(&mut self, view_id: ViewId) {
        let arena = ferrite_ctx::Ctx::arena();

        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        let mut commented_lines = ArenaVec::new_in(&arena);

        let mut first = true;
        let mut uncommenting = true;

        for (cursor_loop_index, (cursor, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            let start_line = self.rope.byte_to_line(cursor.start());
            let end_line = self.rope.byte_to_line(cursor.end());

            let multiline = start_line != end_line;
            let skip_last_line = multiline && self.rope.line_to_byte(end_line) == cursor.end();

            let range = if skip_last_line {
                start_line..end_line
            } else {
                start_line..(end_line + 1)
            };

            for line_idx in range {
                if commented_lines.contains(&line_idx) {
                    continue;
                }

                if first {
                    uncommenting = self.uncomment_line(view_id, line_idx, i);
                    if !uncommenting {
                        self.comment_line(view_id, line_idx, i);
                    }
                    first = false;
                } else if uncommenting {
                    if !self.uncomment_line(view_id, line_idx, i) {
                        continue;
                    }
                } else {
                    self.comment_line(view_id, line_idx, i);
                }

                commented_lines.push(line_idx);
            }

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        self.update_affinity(view_id);

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::None);
    }

    pub fn set_cursor_col(&mut self, view_id: ViewId, cursor_idx: usize, col: usize) {
        let cursor_line_idx = self.cursor_line_idx(view_id, cursor_idx);
        let line = self.rope.line_without_line_ending(cursor_line_idx);
        let mut byte_idx = 0;
        let mut width = 0;
        for grapheme in line.graphemes() {
            if width >= col {
                break;
            }
            byte_idx += grapheme.len_bytes();
            width += grapheme.width(width);
        }
        self.views[view_id].cursors[cursor_idx].position =
            self.rope.line_to_byte(cursor_line_idx) + byte_idx;
    }

    pub fn set_anchor_col(&mut self, view_id: ViewId, cursor_idx: usize, col: usize) {
        let anchor_line_idx = self.anchor_line_idx(view_id, cursor_idx);
        let line = self.rope.line_without_line_ending(anchor_line_idx);
        let mut byte_idx = 0;
        let mut width = 0;
        for grapheme in line.graphemes() {
            if width >= col {
                break;
            }
            byte_idx += grapheme.len_bytes();
            width += grapheme.width(width);
        }
        self.views[view_id].cursors[cursor_idx].anchor =
            self.rope.line_to_byte(anchor_line_idx) + byte_idx;
    }

    pub fn select_all(&mut self, view_id: ViewId) {
        self.history.finish();
        self.views[view_id].cursors.clear();
        self.views[view_id].cursors.first_mut().anchor = 0;
        self.views[view_id].cursors.first_mut().position = self.rope.len_bytes();

        self.update_affinity(view_id);
        self.history.finish();

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.hide_completers();
    }

    fn select_line_raw(&mut self, view_id: ViewId, cursor_idx: usize) {
        {
            let cursor = self.views[view_id].cursors[cursor_idx].position;
            let anchor = self.views[view_id].cursors[cursor_idx].anchor;
            self.views[view_id].cursors[cursor_idx].position = cursor.max(anchor);
            self.views[view_id].cursors[cursor_idx].anchor = cursor.min(anchor);
        }

        {
            let line_idx = self.cursor_line_idx(view_id, cursor_idx);
            let line_start = self.rope.line_to_byte(line_idx + 1);
            self.views[view_id].cursors[cursor_idx].position = line_start;
        }

        {
            let line_idx = self.anchor_line_idx(view_id, cursor_idx);
            let line_start = self.rope.line_to_byte(line_idx);
            self.views[view_id].cursors[cursor_idx].anchor = line_start;
        }
    }

    pub fn select_line(&mut self, view_id: ViewId) {
        self.history.finish();
        for i in 0..self.views[view_id].cursors.len() {
            self.select_line_raw(view_id, i);
        }

        self.views[view_id].coalesce_cursors();
        self.update_affinity(view_id);
        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.history.finish();
        self.hide_completers();
    }

    pub fn remove_line(&mut self, view_id: ViewId) {
        self.views[view_id].coalesce_cursors();

        let cursor_positions = self.get_cursor_positions();

        let cursors = self.get_cursors_sorted(view_id);
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            {
                let line_idx = self.cursor_line_idx(view_id, i);
                let end_byte_idx = self.rope.line_to_byte(line_idx + 1);

                let line_idx = self.anchor_line_idx(view_id, i);
                let start_byte_idx = self.rope.line_to_byte(line_idx);

                self.history
                    .remove(&mut self.rope, start_byte_idx..end_byte_idx);
            }

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        self.restore_cursor_positions(cursor_positions);
        self.views[view_id].coalesce_cursors();

        if self.views[view_id].clamp_cursor {
            self.center_on_main_cursor(view_id);
        }
        self.mark_dirty();
        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.hide_completers();
    }

    pub fn undo(&mut self, view_id: ViewId) {
        let mut cursors = self.get_all_cursors();
        let mut main_edit_view_id = view_id;
        self.history.undo(
            &mut self.rope,
            &mut main_edit_view_id,
            &mut cursors,
            &mut self.dirty,
        );
        for (view_id, view) in &mut self.views {
            match cursors.get(view_id) {
                Some(cursors) => view.cursors.clone_from(cursors),
                None => {
                    if let Some(cursors) = cursors.get(main_edit_view_id) {
                        view.cursors.clone_from(cursors)
                    } else {
                        tracing::warn!("No cursors found");
                    }
                }
            }
        }
        self.ensure_every_cursor_is_valid();
        self.queue_syntax_update();
        if self.views[view_id].clamp_cursor {
            self.center_on_main_cursor(view_id);
        }
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::None);
    }

    pub fn redo(&mut self, view_id: ViewId) {
        let mut cursors = self.get_all_cursors();
        let mut main_edit_view_id = view_id;
        self.history.redo(
            &mut self.rope,
            &mut main_edit_view_id,
            &mut cursors,
            &mut self.dirty,
        );
        for (view_id, view) in &mut self.views {
            match cursors.get(view_id) {
                Some(cursors) => view.cursors.clone_from(cursors),
                None => {
                    if let Some(cursors) = cursors.get(main_edit_view_id) {
                        view.cursors.clone_from(cursors)
                    } else {
                        tracing::warn!("No cursors found");
                    }
                }
            }
        }
        self.ensure_every_cursor_is_valid();
        self.queue_syntax_update();
        if self.views[view_id].clamp_cursor {
            self.center_on_main_cursor(view_id);
        }
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::None);
    }

    pub fn copy(&mut self, view_id: ViewId) -> Result<(), std::io::Error> {
        self.views[view_id].coalesce_cursors();
        let multiple_cursors = self.views[view_id].cursors.len() > 1;
        let mut text = String::new();

        let cursors = self.get_cursors_sorted(view_id);

        for (_, i) in cursors.iter().copied() {
            let start = self.views[view_id].cursors[i].start();
            let end = self.views[view_id].cursors[i].end();
            let (line, copied) = if start == end {
                (
                    true,
                    self.rope
                        .line_without_line_ending(self.cursor_line_idx(view_id, i)),
                )
            } else {
                (false, self.rope.byte_slice(start..end))
            };
            if line && !multiple_cursors {
                text.push('\n')
            }
            for chunk in copied.chunks() {
                text.push_str(chunk);
            }
            if copied.get_line_ending().is_none() && multiple_cursors {
                text.push('\n');
            }
        }
        #[cfg(target_os = "linux")]
        ferrite_clipboard::set_primary(text.clone())?;
        ferrite_clipboard::set_contents(text)
    }

    pub fn cut(&mut self, view_id: ViewId) -> Result<(), std::io::Error> {
        self.copy(view_id)?;
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        for i in 0..self.views[view_id].cursors.len() {
            if !self.views[view_id].cursors[i].has_selection() {
                self.select_line_raw(view_id, i);
            }
        }

        self.views[view_id].coalesce_cursors();

        let cursors = self.get_cursors_sorted(view_id);

        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            let start_byte_idx = self.views[view_id].cursors[i].start();
            let end_byte_idx = self.views[view_id].cursors[i].end();

            self.history
                .remove(&mut self.rope, start_byte_idx..end_byte_idx);

            self.views[view_id].cursors[i].position = start_byte_idx;
            self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;

            if start_byte_idx != end_byte_idx {
                self.mark_dirty();
            }

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        self.ensure_every_cursor_is_valid();
        self.update_affinity(view_id);

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }
        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::None);

        Ok(())
    }

    pub fn paste(&mut self, view_id: ViewId, primary: bool) -> Result<(), std::io::Error> {
        let text = if primary {
            ferrite_clipboard::get_primary()?
        } else {
            ferrite_clipboard::get_contents()?
        };
        let rope = Rope::from_str(&text);

        let lines = rope
            .lines()
            .filter(|line| line.line_without_line_ending(0).len_bytes() > 0)
            .count();

        self.history.finish();

        if self.views[view_id].cursors.len() != lines || self.views[view_id].cursors.len() < 2 {
            // NOTE: this is a bruh ass hack to remove starting newlines added by the copy function
            if self.views[view_id].cursors.len() == 1 {
                let current_line = self.rope.line(self.cursor_line_idx(view_id, 0));
                if current_line.is_whitespace() && rope.line(0).is_whitespace() {
                    self.insert_text(view_id, text.trim_start(), true);
                } else {
                    self.insert_text(view_id, &text, true);
                }
            } else {
                self.insert_text(view_id, &text, true);
            }
            self.history.finish();
            return Ok(());
        }

        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);
        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            let text = rope.line_without_line_ending(cursor_loop_index);
            self.insert_text_raw(
                view_id,
                i,
                &text.to_arena_string(&ferrite_ctx::Ctx::arena()),
                true,
                false,
            );

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }

        self.update_affinity(view_id);
        self.mark_dirty();
        self.ensure_every_cursor_is_valid();
        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::Insert);

        Ok(())
    }

    pub fn paste_with_mouse(
        &mut self,
        view_id: ViewId,
        col: usize,
        line: usize,
    ) -> Result<(), std::io::Error> {
        let col_pos = self.views[view_id].col_pos.floor() as usize;
        let line_pos = self.views[view_id].line_pos.floor() as usize;
        self.views[view_id].cursors.clear();
        self.set_cursor_pos(view_id, 0, col + col_pos, line + line_pos);
        self.set_anchor_pos(view_id, 0, col + col_pos, line + line_pos);
        self.insert_text(view_id, &ferrite_clipboard::get_primary()?, true);
        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.update_completer(Some(view_id), CompleterEvent::None);
        Ok(())
    }

    // TODO make this not use eof
    pub fn trim_start(&mut self, view_id: ViewId) {
        let mut start_white_spaces = 0;
        for ch in self.rope.chars() {
            if ch.is_whitespace() {
                start_white_spaces += 1;
            } else {
                break;
            }
        }
        let byte_end = self.rope.char_to_byte(start_white_spaces);
        self.history.remove(&mut self.rope, 0..byte_end);
        self.eof(view_id, false);
    }

    // TODO make this multicursor aware
    pub fn replace(&mut self, view_id: ViewId, byte_range: Range<usize>, text: &str) {
        self.views[view_id].cursors.clear();
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);
        let (cursor_col, cursor_line) = self.cursor_byte_pos(view_id, 0);
        let (anchor_col, anchor_line) = self.anchor_byte_pos(view_id, 0);
        self.history.replace(&mut self.rope, byte_range, text);
        self.set_cursor_pos(view_id, 0, cursor_col, cursor_line);
        self.set_anchor_pos(view_id, 0, anchor_col, anchor_line);
        self.views[view_id].ensure_cursors_are_valid(&self.rope);
        self.history.finish();
        self.on_file_changed(Some(view_id));
    }

    pub fn reload(&mut self) -> Result<(), BufferError> {
        // TODO: make this a valid ViewId
        let view_id = ViewId::null();
        let Some(path) = &self.file else {
            return Err(BufferError::NoPathSet);
        };
        self.history.finish();
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        let (encoding, rope) = read::read_from_file(path)?;
        self.encoding = encoding;
        let len_bytes = self.rope.len_bytes();
        self.history.replace(&mut self.rope, 0..len_bytes, rope);

        for view in self.views.values_mut() {
            view.coalesce_cursors();
        }

        self.dirty = false;
        self.mark_saved(self.history.current_id());
        self.queue_syntax_update();

        self.history.finish();
        self.on_file_changed(None);
        self.try_update_blame();

        self.ensure_every_cursor_is_valid();
        self.update_completer(None, CompleterEvent::None);

        Ok(())
    }

    pub fn escape(&mut self, view_id: ViewId) {
        if !self.simple && self.views[view_id].completer.visible {
            self.views[view_id].completer.visible = false;
            return;
        }

        if self.views[view_id].searcher.is_some() || self.views[view_id].replacement.is_some() {
            self.views[view_id].searcher = None;
            self.views[view_id].replacement = None;
            return;
        }

        if self.views[view_id].cursors.len() > 1 {
            self.views[view_id].cursors.clear();
            if self.views[view_id].clamp_cursor {
                self.center_on_cursor(view_id, 0);
            }
            return;
        }

        if self.views[view_id].cursors.first().has_selection() {
            self.views[view_id].cursors.first_mut().anchor =
                self.views[view_id].cursors.first().position;
            if self.views[view_id].clamp_cursor {
                self.scroll_main_cursor_into_view(view_id);
            }
        }
    }

    pub fn handle_click(
        &mut self,
        view_id: ViewId,
        clicks: usize,
        spawn_cursor: bool,
        column: usize,
        line: usize,
    ) -> Result<(), std::io::Error> {
        self.history.finish();
        let column = column + self.views[view_id].col_pos as usize;
        let line = line + self.views[view_id].line_pos as usize;
        let cursor_idx = if spawn_cursor {
            self.views[view_id].cursors.push(Cursor::default());
            self.views[view_id].cursors.len() - 1
        } else {
            self.views[view_id].cursors.clear();
            0
        };
        self.set_cursor_pos(view_id, cursor_idx, column, line);
        self.set_anchor_pos(view_id, cursor_idx, column, line);
        self.views[view_id].cursors[cursor_idx].affinity =
            self.cursor_grapheme_column(view_id, cursor_idx);

        match clicks {
            2 => {
                self.select_word_raw(view_id, cursor_idx);
                if !spawn_cursor {
                    self.copy_selection_to_primary(view_id)?;
                }
            }
            3 => {
                self.select_line_raw(view_id, cursor_idx);
                if !spawn_cursor {
                    self.copy_selection_to_primary(view_id)?;
                }
            }
            _ => (),
        }

        self.views[view_id].coalesce_cursors();
        self.hide_completers();

        Ok(())
    }

    pub fn handle_drag(&mut self, view_id: ViewId, column: usize, line: usize) {
        let buffer_column = column + self.views[view_id].col_pos as usize;
        let buffer_line = line + self.views[view_id].line_pos as usize;
        let cursor_idx = self.views[view_id].cursors.len() - 1;
        self.set_cursor_pos(view_id, cursor_idx, buffer_column, buffer_line);
        self.views[view_id].coalesce_cursors();

        self.scroll_drag_into_view(view_id, column, line);

        self.update_affinity(view_id);
        self.history.finish();
        self.hide_completers();
    }

    pub fn scroll_drag_into_view(&mut self, view_id: ViewId, column: usize, line: usize) {
        let view_lines = self.views[view_id].view_lines;
        let view_columns = self.views[view_id].view_columns;
        let now = Instant::now();
        let since = now.duration_since(self.last_drag_selection_scroll);
        let duration = Duration::from_millis(50);
        if since < duration {
            // TODO: we do not get to run this so the animation from this wake does not really
            // work as we dont have a drag event that causes us to enter this function
            ferrite_runtime::control_flow::wait_max(duration - since);
        } else {
            {
                let distance_to_top = line;
                let distance_to_bottom = view_lines.saturating_sub(line);
                if distance_to_top < 2 && distance_to_top <= distance_to_bottom {
                    self.last_drag_selection_scroll = now;
                    // TODO: make column and line signed and use the amount of
                    // distance cursor is outside to increase speed
                    self.vertical_scroll(view_id, -3.0);
                } else if distance_to_bottom < 2 {
                    self.last_drag_selection_scroll = now;
                    // TODO: make column and line signed and use the amount of
                    // distance cursor is outside to increase speed
                    self.vertical_scroll(view_id, 3.0);
                }
            }
            {
                let distance_to_left = column;
                let distance_to_right = view_columns.saturating_sub(column);
                if distance_to_left < 2 && distance_to_left <= distance_to_right {
                    self.last_drag_selection_scroll = now;
                    // TODO: make column and line signed and use the amount of
                    // distance cursor is outside to increase speed
                    self.horizontal_scroll(view_id, -5.0);
                } else if distance_to_right < 2 {
                    self.last_drag_selection_scroll = now;
                    // TODO: make column and line signed and use the amount of
                    // distance cursor is outside to increase speed
                    self.horizontal_scroll(view_id, 5.0);
                }
                // TODO: clamp after scroll
            }
        }
    }

    pub fn set_cursor_pos(
        &mut self,
        view_id: ViewId,
        cursor_index: usize,
        col: usize,
        line: usize,
    ) {
        let line_idx: usize = line.min(self.rope.len_lines().saturating_sub(1));

        let next_line = self.rope.line_without_line_ending(line_idx);
        let next_width = next_line.width(0);
        let next_line_start = self.rope.line_to_byte(line_idx);

        if next_width < col {
            self.views[view_id].cursors[cursor_index].position =
                next_line_start + next_line.len_bytes();
        } else {
            let mut width = 0;
            let mut byte_idx = 0;
            for grapeheme in next_line.graphemes() {
                if width >= col {
                    break;
                }
                width += grapeheme.width(width);
                byte_idx += grapeheme.len_bytes();
            }
            self.views[view_id].cursors[cursor_index].position = next_line_start + byte_idx;
        }
    }

    pub fn set_anchor_pos(
        &mut self,
        view_id: ViewId,
        cursor_index: usize,
        col: usize,
        line: usize,
    ) {
        let line_idx: usize = line.min(self.rope.len_lines().saturating_sub(1));

        let next_line = self.rope.line_without_line_ending(line_idx);
        let next_width = next_line.width(0);
        let next_line_start = self.rope.line_to_byte(line_idx);

        if next_width < col {
            self.views[view_id].cursors[cursor_index].anchor =
                next_line_start + next_line.len_bytes();
        } else {
            let mut width = 0;
            let mut byte_idx = 0;
            for grapeheme in next_line.graphemes() {
                if width >= col {
                    break;
                }
                width += grapeheme.width(width);
                byte_idx += grapeheme.len_bytes();
            }
            self.views[view_id].cursors[cursor_index].anchor = next_line_start + byte_idx;
        }
    }

    pub fn select_area(&mut self, view_id: ViewId, cursor: Point<usize>, anchor: Point<usize>) {
        self.views[view_id].cursors.clear();
        self.set_cursor_pos(view_id, 0, cursor.column, cursor.line);
        self.set_anchor_pos(view_id, 0, anchor.column, anchor.line);

        self.update_affinity(view_id);
        self.history.finish();
        self.hide_completers();
    }

    pub fn select_byte_range(&mut self, view_id: ViewId, cursor: usize, anchor: usize) {
        self.views[view_id].cursors.clear();

        self.views[view_id].cursors[0].position = cursor;
        self.views[view_id].cursors[0].anchor = anchor;

        self.ensure_every_cursor_is_valid();
        self.update_affinity(view_id);
        self.history.finish();
        self.hide_completers();
    }

    pub fn copy_selection_to_primary(&mut self, _view_id: ViewId) -> Result<(), std::io::Error> {
        #[cfg(any(
            target_os = "linux",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        {
            let start = self.views[_view_id].cursors.first().start();
            let end = self.views[_view_id].cursors.first().end();
            ferrite_clipboard::set_primary(self.rope.byte_slice(start..end).to_string())?;
        }

        Ok(())
    }

    pub fn center_on_main_cursor(&mut self, view_id: ViewId) {
        if self.views[view_id].cursors.len() > 1 {
            return;
        }

        self.center_on_cursor(view_id, 0);
    }

    pub fn center_on_cursor(&mut self, view_id: ViewId, cursor_idx: usize) {
        {
            let cursor_line = self
                .rope
                .byte_to_line(self.views[view_id].cursors[cursor_idx].position);
            let start_line = self.views[view_id].line_pos_floored();
            let end_line = start_line + self.views[view_id].view_lines;
            if cursor_line < start_line || cursor_line >= end_line {
                self.views[view_id].line_pos =
                    cursor_line.saturating_sub(self.views[view_id].view_lines / 2) as f64;
            }
        }

        {
            let cursor_col = self.cursor_grapheme_column(view_id, cursor_idx);
            let start_col = self.views[view_id].col_pos_floored();
            let end_col = start_col + self.views[view_id].view_columns;

            if cursor_col <= start_col {
                self.horizontal_scroll(view_id, -((start_col - cursor_col) as f64));
            } else if cursor_col >= end_col {
                self.horizontal_scroll(view_id, (cursor_col - end_col + 1) as f64);
            }
        }
    }

    pub fn scroll_main_cursor_into_view(&mut self, view_id: ViewId) {
        if self.views[view_id].cursors.len() > 1 {
            return;
        }

        self.scroll_cursor_into_view(view_id, 0);
    }

    pub fn scroll_cursor_into_view(&mut self, view_id: ViewId, cursor_idx: usize) {
        {
            let cursor_line = self
                .rope
                .byte_to_line(self.views[view_id].cursors[cursor_idx].position);
            let start_line = self.views[view_id].line_pos_floored();
            let end_line = start_line + self.views[view_id].view_lines;
            if cursor_line < start_line {
                self.views[view_id].line_pos = cursor_line as f64;
            } else if cursor_line >= end_line {
                self.views[view_id].line_pos =
                    (cursor_line - self.views[view_id].view_lines + 1) as f64;
            }
        }

        {
            let cursor_col = self.cursor_grapheme_column(view_id, cursor_idx);
            let start_col = self.views[view_id].col_pos_floored();
            let end_col = start_col + self.views[view_id].view_columns;

            if cursor_col <= start_col {
                self.horizontal_scroll(view_id, -((start_col - cursor_col) as f64));
            } else if cursor_col >= end_col {
                self.horizontal_scroll(view_id, (cursor_col - end_col + 1) as f64);
            }
        }
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn mark_clean(&mut self) {
        self.dirty = false;
    }

    pub fn get_last_used_view(&self) -> Option<ViewId> {
        if self.views.contains_key(self.last_used_view) {
            Some(self.last_used_view)
        } else {
            self.views.keys().next()
        }
    }

    pub fn update_interact(&mut self, view_id: Option<ViewId>) {
        self.last_interact_time = SystemTime::now();
        if let Some(view_id) = view_id {
            self.last_used_view = view_id;
            self.main_view.clone_from(&self.views[view_id]);
        }
    }

    pub fn queue_syntax_update(&mut self) {
        if let Some(syntax) = &mut self.syntax {
            syntax.update_text(self.rope.clone());
        }
    }

    pub fn get_syntax(&self) -> Option<&Syntax> {
        self.syntax.as_ref()
    }

    pub fn get_syntax_mut(&mut self) -> Option<&mut Syntax> {
        self.syntax.as_mut()
    }

    pub fn view_range(&self, view_id: ViewId) -> Range<usize> {
        let start_line = self.views[view_id]
            .line_pos_floored()
            .min(self.rope.len_lines().saturating_sub(1));
        let start = self.rope.line_to_byte(start_line);
        let end = self
            .rope
            .try_line_to_byte(start_line + self.views[view_id].view_lines)
            .unwrap_or_else(|_| self.rope.len_bytes());
        start..end
    }

    pub fn view_range_lines(&self, view_id: ViewId) -> Range<usize> {
        let view = &self.views[view_id];
        let start_line = cmp::min(self.rope.len_lines(), view.line_pos_floored());
        let end_line = cmp::min(
            self.rope.len_lines(),
            view.view_lines + view.line_pos_floored(),
        );

        start_line..end_line
    }

    pub fn start_search(
        &mut self,
        view_id: ViewId,
        proxy: Box<dyn EventLoopProxy<UserEvent>>,
        query: String,
        case_insensitive: bool,
    ) {
        let cursor_pos = self.views[view_id].cursors.first().position;
        if let Some(searcher) = &mut self.views[view_id].searcher {
            searcher.update_query(query, case_insensitive, cursor_pos);
        } else {
            let searcher = BufferSearcher::new(
                proxy,
                query,
                self.rope.clone(),
                case_insensitive,
                self.views[view_id].cursors.first().position,
            );
            self.views[view_id].searcher = Some(searcher);
        }
    }

    pub fn next_match(&mut self, view_id: ViewId) {
        if let Some(searcher) = &mut self.views[view_id].searcher
            && let Some(search_match) = searcher.get_next_match()
        {
            self.select_byte_range(view_id, search_match.end_byte, search_match.start_byte);
            self.center_on_main_cursor(view_id);
        }
    }

    pub fn prev_match(&mut self, view_id: ViewId) {
        if let Some(searcher) = &mut self.views[view_id].searcher
            && let Some(search_match) = searcher.get_prev_match()
        {
            self.select_byte_range(view_id, search_match.end_byte, search_match.start_byte);
            self.center_on_main_cursor(view_id);
        }
    }

    pub fn cursor_is_eof(&self, view_id: ViewId, cursor_index: usize) -> bool {
        self.views[view_id].cursors[cursor_index].position == self.rope.len_bytes()
    }

    pub fn revert_buffer(&mut self, view_id: ViewId) {
        let mut index = 0;
        while self.dirty {
            self.undo(view_id);
            index += 1;
            if index > 1000 {
                tracing::error!("Infinte loop in revert buffer");
                break;
            }
        }
    }

    pub fn get_selection(&self, view_id: ViewId, cursor_index: usize) -> String {
        let start = self.views[view_id].cursors[cursor_index].start();
        let end = self.views[view_id].cursors[cursor_index].end();
        let slice = self.rope.byte_slice(start..end);
        slice.to_string()
    }

    pub fn mark_history_dirty(&mut self) {
        self.history.mark_all_dirty();
    }

    pub fn mark_saved(&mut self, id: u64) {
        self.dirty = self.history.save(id);
        if self.language_name() == "text" {
            self.auto_detect_language(LanguageAutoDetect::Path);
        }
        self.last_save_time = SystemTime::now();
    }

    pub fn len_bytes(&self) -> usize {
        self.rope.len_bytes()
    }

    pub fn guess_indent(&self, byte_index: usize, include_current_line: bool) -> String {
        let line_idx = self.rope.byte_to_line(byte_index);
        for line_idx in (0..(line_idx + include_current_line as usize)).rev() {
            let line = self.rope.line_without_line_ending(line_idx);
            if line.len_bytes() == 0 {
                continue;
            }

            let mut indent = String::new();
            for grapheme in line.graphemes() {
                if !grapheme.is_whitespace() {
                    break;
                }
                indent.extend(grapheme.chunks());
            }

            return self.indent.from_width(Rope::from_str(&indent).width(0));
        }
        String::new()
    }

    pub fn sort_lines(&mut self, view_id: ViewId, asc: bool) {
        let arena = ferrite_ctx::Ctx::arena();
        if self.views[view_id].cursors.len() > 1 {
            return;
        }

        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);
        let start = self
            .rope
            .byte_to_line(self.views[view_id].cursors.first().start());
        let end = self
            .rope
            .byte_to_line(self.views[view_id].cursors.first().end());

        let last_line_at_start = self.views[view_id]
            .cursors
            .first()
            .position
            .max(self.views[view_id].cursors.first().anchor)
            == self.rope.line_to_byte(end);

        let end = if last_line_at_start {
            end.saturating_sub(1).max(start)
        } else {
            end
        };

        if end == start {
            return;
        }

        let start_byte = self.rope.line_to_byte(start);
        let end_byte = self.rope.end_of_line_byte(end);

        let cloned_rope = self.rope.clone();
        let mut lines: ArenaVec<RopeSlice> = cloned_rope
            .byte_slice(start_byte..end_byte)
            .lines()
            .collect_in(&*arena);
        lines.sort_by(|lhs, rhs| {
            let lhs = lhs.trim_start_whitespace();
            let rhs = rhs.trim_start_whitespace();
            for (lhs, rhs) in lhs.chunks().zip(rhs.chunks()) {
                match ferrite_utility::natural_cmp::natural_cmp(lhs, rhs) {
                    cmp::Ordering::Equal => continue,
                    ordering if asc => return ordering.reverse(),
                    ordering => return ordering,
                }
            }
            cmp::Ordering::Equal
        });

        self.history.remove(&mut self.rope, start_byte..end_byte);
        let inserted_bytes = 0;
        for line in lines {
            self.history
                .insert(&mut self.rope, start_byte + inserted_bytes, line);
        }

        self.views[view_id].ensure_cursors_are_valid(&self.rope);
        self.mark_dirty();
        self.ensure_every_cursor_is_valid();

        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.hide_completers();
    }

    pub fn replace_all(&mut self, view_id: ViewId, replacement: String) {
        let cursors = self.get_all_cursors();
        let view = &mut self.views[view_id];
        if let Some(searcher) = &mut view.searcher {
            self.history.begin(view_id, cursors, self.dirty);
            let matches = searcher.get_matches();
            let guard = matches.lock().unwrap();
            let (matches, _) = &*guard;

            let mut diff: i64 = 0;
            for m in matches {
                let start_byte_idx = (m.start_byte as i64 + diff) as usize;
                let end_byte_idx = (m.end_byte as i64 + diff) as usize;
                self.history
                    .replace(&mut self.rope, start_byte_idx..end_byte_idx, &replacement);
                let match_len = (end_byte_idx - start_byte_idx) as i64;
                let replacement_diff = replacement.len() as i64 - match_len;
                diff += replacement_diff;

                for cursor in &mut *view.cursors {
                    if cursor.position > start_byte_idx {
                        cursor.position = (cursor.position as i64 + replacement_diff) as usize;
                    }

                    if cursor.anchor > start_byte_idx {
                        cursor.anchor = (cursor.anchor as i64 + replacement_diff) as usize;
                    }
                }
            }

            searcher.update_buffer(self.rope.clone(), None);

            self.views[view_id].ensure_cursors_are_valid(&self.rope);
            self.mark_dirty();
            self.ensure_every_cursor_is_valid();

            if self.views[view_id].clamp_cursor {
                self.scroll_main_cursor_into_view(view_id);
            }

            self.history.finish();
            self.on_file_changed(Some(view_id));
            self.hide_completers();
        }
    }

    pub fn is_disposable(&self) -> bool {
        !self.is_dirty()
            && !self.non_disposable
            && self.rope().len_bytes() == 0
            && self.views.is_empty()
            && self.file.is_none()
    }

    pub fn get_next_file(&self) -> Result<PathBuf, anyhow::Error> {
        let arena = ferrite_ctx::Ctx::arena();
        let Some(file) = &self.file else {
            anyhow::bail!("Cannot rotate buffer has no path");
        };

        if file.extension().is_none() {
            anyhow::bail!("Cannot rotate buffer has no file extension");
        };

        let Some(name) = file.file_name() else {
            anyhow::bail!("Cannot rotate buffer has no file name");
        };
        let current_file_name = name.to_string_lossy();

        let Some(stem) = file.file_stem() else {
            anyhow::bail!("Cannot rotate buffer has no file name");
        };
        let current_file_stem = stem.to_string_lossy();

        let Some(parent) = file.parent() else {
            anyhow::bail!("Cannot rotate path has no parent directory");
        };

        let mut entries = ArenaVec::new_in(&arena);

        for entry in fs::read_dir(parent)? {
            let Ok(entry) = entry else {
                continue;
            };

            let path = entry.path();

            let Some(stem) = path.file_stem() else {
                continue;
            };

            let Some(name) = path.file_name() else {
                continue;
            };

            let stem = stem.to_string_lossy();
            let name: String = name.to_string_lossy().into();

            if stem == current_file_stem {
                entries.push((name, path));
            }
        }

        entries.sort_by(|(a, _), (b, _)| a.cmp(b));

        let index = entries
            .iter()
            .position(|(name, _)| *name == current_file_name)
            .unwrap_or_default();

        Ok(entries[(index + 1) % entries.len()].1.clone())
    }

    pub fn replace_current_match(&mut self, view_id: ViewId) {
        let view = &mut self.views[view_id];
        if let (Some(searcher), Some(replacement)) = (&mut view.searcher, view.replacement.clone())
        {
            if let Some(search_match) = searcher.get_current_match() {
                self.select_byte_range(view_id, search_match.end_byte, search_match.start_byte);
                self.insert_text(view_id, &replacement, false);
            } else {
                searcher.get_next_match();
            }
        }
    }

    pub fn create_view(&mut self) -> ViewId {
        self.views.insert(self.main_view.clone())
    }

    pub fn get_first_view(&self) -> Option<ViewId> {
        self.views.keys().next()
    }

    pub fn get_first_view_or_create(&mut self) -> ViewId {
        self.views
            .keys()
            .next()
            .unwrap_or_else(|| self.create_view())
    }

    pub fn remove_view(&mut self, view_id: ViewId) {
        self.views.remove(view_id);
    }

    pub fn ensure_every_cursor_is_valid(&mut self) {
        for view in self.views.values_mut() {
            view.ensure_cursors_are_valid(&self.rope);
            view.line_pos = self.rope.len_lines().min(view.line_pos_floored()) as f64;
        }
        self.main_view.ensure_cursors_are_valid(&self.rope);
    }

    pub fn number(&mut self, view_id: ViewId, number: Option<i64>) {
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);
        let start = number.unwrap_or(0);
        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();

            let text = (start + cursor_loop_index as i64).to_string();
            let inserted_bytes = text.len();
            if self.views[view_id].cursors[i].has_selection() {
                let start_byte_idx = self.views[view_id].cursors[i].start();
                let end_byte_idx = self.views[view_id].cursors[i].end();

                self.history
                    .replace(&mut self.rope, start_byte_idx..end_byte_idx, text);
                self.views[view_id].cursors[i].position = self.views[view_id].cursors[i].start();
                self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;
            } else {
                self.history.insert(
                    &mut self.rope,
                    self.views[view_id].cursors[i].position,
                    text,
                );
            };

            self.views[view_id].cursors[i].position += inserted_bytes;
            self.views[view_id].cursors[i].anchor = self.views[view_id].cursors[i].position;

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }

        self.update_affinity(view_id);
        self.mark_dirty();
        self.ensure_every_cursor_is_valid();

        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.hide_completers();
    }

    pub fn trim_trailing_whitespace(&mut self) {
        // TODO: Make this a valid ViewId
        let view_id = ViewId::null();
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        let cursor_positions = self.get_cursor_positions();

        let mut cursor_lines = HashSet::new();
        for view in self.views.values() {
            for cursor in &view.cursors[..] {
                cursor_lines.insert(self.rope.byte_to_line(cursor.position));
            }
        }

        let mut edited = false;
        for i in 0..self.rope.len_lines() {
            if cursor_lines.contains(&i) {
                continue;
            }
            let line = self.rope.line_without_line_ending(i);
            let line_len_bytes = line.len_bytes();
            let line_start_byte_idx = self.rope.line_to_byte(i);

            {
                let mut last_non_whitespace_byte_idx = 0;
                let mut byte_idx = 0;
                for grapheme in line.graphemes() {
                    if !grapheme.is_whitespace() {
                        last_non_whitespace_byte_idx = byte_idx + grapheme.len_bytes();
                    }
                    byte_idx += grapheme.len_bytes();
                }

                edited |= self.history.remove(
                    &mut self.rope,
                    (line_start_byte_idx + last_non_whitespace_byte_idx)
                        ..(line_start_byte_idx + line_len_bytes),
                );
            }
        }

        if edited {
            self.restore_cursor_positions(cursor_positions);
            self.mark_dirty();
            self.history.finish();
            self.on_file_changed(None);
            self.update_completer(None, CompleterEvent::None);
        }
    }

    pub fn get_view_selection(&self, view_id: ViewId) -> Vec<Selection> {
        let view = &self.views[view_id];
        let mut output = Vec::new();
        let view_start_byte = self.rope.line_to_byte(
            self.views[view_id]
                .line_pos_floored()
                .min(self.rope.len_lines()),
        );
        let view_end_byte = self.rope.line_to_byte(
            (self.views[view_id].line_pos_floored() + self.views[view_id].view_lines)
                .min(self.rope.len_lines()),
        );
        let view_cursor = Cursor {
            position: view_start_byte,
            anchor: view_end_byte,
            affinity: 0,
        };
        for i in 0..view.cursors.len() {
            {
                let cursor = self.views[view_id].cursors[i];
                if !view_cursor.intersects(cursor) {
                    continue;
                }
                if cursor.position == cursor.anchor {
                    continue;
                }
            }

            let pos = Point {
                line: self.cursor_line_idx(view_id, i) as i64,
                column: self.cursor_grapheme_column(view_id, i) as i64,
            };

            let anchor = Point {
                line: self.anchor_line_idx(view_id, i) as i64,
                column: self.anchor_grapheme_column(view_id, i) as i64,
            };

            let mut start = pos.min(anchor);
            let mut end = pos.max(anchor);
            start.line -= view.line_pos as i64;
            end.line -= view.line_pos as i64;
            start.column -= view.col_pos as i64;
            end.column -= view.col_pos as i64;
            output.push(Selection { start, end });
        }
        output
    }

    #[allow(clippy::type_complexity)]
    pub fn get_cursor_positions(&self) -> SecondaryMap<ViewId, Vec<(Point<usize>, Point<usize>)>> {
        let mut map = SecondaryMap::new();
        for view_id in self.views.keys() {
            let mut cursor_positions = Vec::new();
            for i in 0..self.views[view_id].cursors.len() {
                let pos = Point {
                    line: self.cursor_line_idx(view_id, i),
                    column: self.cursor_grapheme_column(view_id, i),
                };

                let anchor = Point {
                    line: self.anchor_line_idx(view_id, i),
                    column: self.anchor_grapheme_column(view_id, i),
                };

                cursor_positions.push((pos, anchor));
            }
            map.insert(view_id, cursor_positions);
        }
        map
    }

    #[allow(clippy::type_complexity)]
    pub fn restore_cursor_positions(
        &mut self,
        map: SecondaryMap<ViewId, Vec<(Point<usize>, Point<usize>)>>,
    ) {
        for (view_id, cursor_positions) in map {
            for (i, (pos, anchor)) in cursor_positions.into_iter().enumerate() {
                self.set_cursor_pos(view_id, i, pos.column, pos.line);
                self.set_anchor_pos(view_id, i, anchor.column, anchor.line);
            }
            self.views[view_id].coalesce_cursors();
        }
        self.ensure_every_cursor_is_valid();
    }

    pub fn get_all_cursors(&self) -> SecondaryMap<ViewId, Vec1<Cursor>> {
        let mut map = SecondaryMap::new();
        for (view_id, view) in &self.views {
            map.insert(view_id, view.cursors.clone());
        }

        map
    }

    fn get_cursors_sorted(&self, view_id: ViewId) -> Vec<(Cursor, usize)> {
        let mut cursors: Vec<_> = self.views[view_id]
            .cursors
            .iter()
            .enumerate()
            .map(|(i, cursor)| (*cursor, i))
            .collect();
        cursors.sort();
        cursors
    }

    pub fn new_line_without_breaking(&mut self, view_id: ViewId) {
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);

        self.end_raw(view_id, false);
        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);

        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();
            self.insert_text_raw(view_id, i, "\n", true, false);

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }

        self.update_affinity(view_id);
        self.mark_dirty();
        self.ensure_every_cursor_is_valid();

        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.hide_completers();
    }

    pub fn new_line_above_without_breaking(&mut self, view_id: ViewId) {
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);
        self.home_raw(view_id, false, false);
        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);

        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();
            let indent = self.guess_indent(self.views[view_id].cursors[i].position, true);
            self.insert_text_raw(view_id, i, "\n", false, false);
            let cursor = &mut self.views[view_id].cursors[i];
            cursor.position -= 1;
            cursor.anchor -= 1;
            self.insert_text_raw(view_id, i, &indent, false, false);

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }

        self.update_affinity(view_id);
        self.mark_dirty();
        self.ensure_every_cursor_is_valid();

        self.history.finish();
        self.on_file_changed(Some(view_id));
        self.hide_completers();
    }

    pub fn update_searchers(&mut self) {
        for view in self.views.values_mut() {
            if let Some(searcher) = &mut view.searcher {
                searcher.update_buffer(self.rope.clone(), None);
            }
        }
    }

    pub fn on_file_changed(&mut self, view_id: Option<ViewId>) {
        self.update_interact(view_id);
        self.last_edit_time = Instant::now();
        if !self.simple {
            self.update_searchers();
            self.find_conflicts();
            self.queue_syntax_update();
            self.update_line_diff(false);

            if let Some(view_id) = view_id {
                // Do not update word list if typing
                if !self.views[view_id].completer.visible {
                    self.completion_source.update_words(self.rope.clone());
                }
            } else {
                self.completion_source.update_words(self.rope.clone());
            }
        }
    }

    pub fn update_line_diff(&mut self, update_before: bool) {
        if update_before && let Some(file) = &self.file {
            self.line_diff.update_before(file.clone());
        }
        self.line_diff.update_after(self.rope.clone());
    }

    pub fn get_buffer_data(&self, view_id: ViewId) -> Option<persistance::Buffer> {
        let path = self.file()?;
        Some(persistance::Buffer {
            path: path.to_path_buf(),
            cursors: self.views[view_id].cursors.clone(),
            line_pos: self.line_pos(view_id),
            col_pos: self.col_pos(view_id),
            indent: self.indent,
            language: if self.language_overridden {
                Some(self.language_name().into())
            } else {
                None
            },
            last_interact_time: self.last_interact_time,
        })
    }

    pub fn write_buffer_data(&self, view_id: ViewId, buffer_data: &mut persistance::Buffer) {
        if buffer_data.cursors != self.views[view_id].cursors {
            buffer_data
                .cursors
                .replace_with_slice(&self.views[view_id].cursors);
        }
        buffer_data.line_pos = self.line_pos(view_id);
        buffer_data.col_pos = self.col_pos(view_id);
        buffer_data.indent = self.indent;
        buffer_data.last_interact_time = self.last_interact_time;
        if self.language_overridden && Some(self.language_name()) != buffer_data.language.as_deref()
        {
            buffer_data.language = Some(self.language_name().into());
        }
    }

    pub fn load_view_data(&mut self, view_id: ViewId, buffer_data: &persistance::Buffer) {
        self.views[view_id].cursors = buffer_data.cursors.clone();
        self.views[view_id].ensure_cursors_are_valid(&self.rope);
        self.views[view_id].line_pos = buffer_data.line_pos as f64;
        self.views[view_id].col_pos = buffer_data.col_pos as f64;
    }

    pub fn load_buffer_data(&mut self, buffer_data: &persistance::Buffer) {
        if let Some(lang) = &buffer_data.language {
            if let Err(err) = self.set_langauge(&lang, get_proxy()) {
                tracing::error!("Error loading buffer data: {err}");
            }
            self.language_overridden = true;
        }
        self.indent = buffer_data.indent;
        self.last_interact_time = buffer_data.last_interact_time;

        self.main_view.cursors = buffer_data.cursors.clone();
        self.main_view.ensure_cursors_are_valid(&self.rope);
        self.main_view.line_pos = buffer_data.line_pos as f64;
        self.main_view.col_pos = buffer_data.col_pos as f64;
    }

    pub fn find_conflicts(&mut self) {
        let conflicts_ptr = self.conflicts.clone();
        let proxy = get_proxy();
        let rope = self.rope.clone();
        rayon::spawn(move || {
            let arena = ferrite_ctx::Ctx::arena();
            let start = Instant::now();
            let mut conflicts = ArenaVec::new_in(&arena);
            enum Stage {
                Searching,
                Current(usize),
                Incomming(usize, usize),
            }
            let mut stage = Stage::Searching;
            for (i, line) in rope.lines().enumerate() {
                match stage {
                    Stage::Searching => {
                        if line.starts_with("<<<<<<<") {
                            stage = Stage::Current(i);
                        }
                    }
                    Stage::Current(start) => {
                        if line.starts_with("<<<<<<<") {
                            stage = Stage::Current(i);
                            continue;
                        }

                        if line.starts_with("=======") {
                            stage = Stage::Incomming(start, i);
                        }
                    }
                    Stage::Incomming(current_start, start) => {
                        if line.starts_with("<<<<<<<") {
                            stage = Stage::Current(i);
                            continue;
                        }

                        if line.starts_with(">>>>>>>") {
                            stage = Stage::Searching;
                        }

                        conflicts.push((current_start, start, i + 1));
                    }
                }
            }
            {
                let mut guard = conflicts_ptr.lock().unwrap();
                guard.clear();
                guard.extend_from_slice(&conflicts);
            }
            tracing::debug!(
                "Finding conflicts took: {:?}",
                Instant::now().duration_since(start)
            );

            drop(conflicts);
            drop(arena);
            ferrite_ctx::Ctx::arena_mut().reset();
            proxy.request_render("parsing of git conflic done");
        });
    }

    fn do_completion(&mut self, view_id: ViewId) {
        self.history
            .begin(view_id, self.get_all_cursors(), self.dirty);
        for cursor in self.views[view_id].cursors.iter_mut() {
            let start_byte_idx = self.rope.prev_non_word_byte(cursor.position);
            let end_byte_idx = cursor.end();
            cursor.position = end_byte_idx;
            cursor.anchor = start_byte_idx;
        }

        self.views[view_id].coalesce_cursors();
        let cursors = self.get_cursors_sorted(view_id);

        for (cursor_loop_index, (_, i)) in cursors.iter().copied().enumerate() {
            let before_len_bytes = self.rope.len_bytes();
            self.insert_text_raw(
                view_id,
                i,
                &self.views[view_id].completer.get_completion(),
                false,
                false,
            );

            let after_len_bytes = self.rope.len_bytes();
            let diff_len_bytes = after_len_bytes as i64 - before_len_bytes as i64;
            for (_, i) in cursors.iter().copied().skip(cursor_loop_index + 1) {
                let cursor = &mut self.views[view_id].cursors[i];
                cursor.position = (cursor.position as i64 + diff_len_bytes) as usize;
                cursor.anchor = (cursor.anchor as i64 + diff_len_bytes) as usize;
            }
        }

        if self.views[view_id].clamp_cursor {
            self.scroll_main_cursor_into_view(view_id);
        }

        self.update_affinity(view_id);
        self.ensure_every_cursor_is_valid();
        self.mark_dirty();
        self.history.finish();

        self.on_file_changed(Some(view_id));
        self.hide_completers();
    }

    fn hide_completers(&mut self) {
        for view in self.views.values_mut() {
            view.completer.visible = false;
        }
    }

    // TODO refactor this stupid function, its should be two functions
    #[profiling::function]
    fn update_completer(&mut self, view_id: Option<ViewId>, completer_event: CompleterEvent) {
        match completer_event {
            CompleterEvent::Insert => {
                profiling::scope!("insert");
                if let Some(view_id) = view_id {
                    self.views[view_id].completer.visible = true;
                    let cursor_pos = self.views[view_id].cursors[0].position;
                    let before = self.rope.prev_non_word_byte(cursor_pos);
                    let query = self.rope.byte_slice(before..cursor_pos).to_string();
                    self.views[view_id]
                        .completer
                        .update_query(self.completion_source.words.clone(), query);
                }
            }
            CompleterEvent::None => {
                profiling::scope!("none");
                if let Some(view_id) = view_id {
                    let cursor_pos = self.views[view_id].cursors[0].position;
                    let before = self.rope.prev_non_word_byte(cursor_pos);
                    let query = self.rope.byte_slice(before..cursor_pos).to_string();
                    self.views[view_id]
                        .completer
                        .update_query(self.completion_source.words.clone(), query);
                }
            }
        };
    }

    pub fn try_update_blame(&mut self) {
        if let Some(file) = &self.file {
            self.blame.request_update(file.to_path_buf(), get_proxy());
        }
    }

    pub fn stage_selected_hunks(&mut self, view_id: ViewId) -> Result<(), BufferError> {
        let Some(file) = &self.file else {
            return Err(BufferError::NoPathSet);
        };
        let cursor = self.views[view_id].cursors.first();
        let start_line_idx = self.rope.byte_to_line(cursor.start());
        let end_line_idx = self.rope.byte_to_line(cursor.end());
        ferrite_git::diff::stage_line_range(
            self.rope.clone(),
            file,
            (start_line_idx..end_line_idx).into(),
        )?;

        Ok(())
    }
}

enum CompleterEvent {
    Insert,
    None,
}

#[derive(Debug, PartialEq, Eq)]
enum Skipping {
    Whitespace,
    WordChar,
    Other,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanguageAutoDetect {
    Path,
    Content,
    All,
}

/// Copied from core internals
#[inline]
const fn is_utf8_char_boundary(byte: u8) -> bool {
    // This is bit magic equivalent to: b < 128 || b >= 192
    (byte as i8) >= -0x40
}
