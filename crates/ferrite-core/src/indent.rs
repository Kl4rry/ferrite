use std::num::NonZeroUsize;

use detect_indent::IndentKind;
use ferrite_utility::graphemes::TAB_WIDTH;
use ropey::RopeSlice;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
pub enum Indentation {
    Tabs,
    Spaces(NonZeroUsize),
}

impl Default for Indentation {
    fn default() -> Self {
        Self::Spaces(NonZeroUsize::new(4).unwrap())
    }
}

impl Indentation {
    pub fn detect_indent_rope(rope: RopeSlice, default: Indentation) -> Indentation {
        let mut buffer = String::with_capacity(10240);
        for chunk in rope.chunks() {
            if chunk.len() + buffer.len() > buffer.capacity() {
                break;
            }
            buffer.push_str(chunk);
        }
        Self::detect_indent(&buffer, default)
    }

    pub fn detect_indent(text: &str, default: Indentation) -> Indentation {
        let indent = detect_indent::detect_indent(text);
        if indent.amount() == 0 {
            return default;
        }
        match indent.kind() {
            Some(IndentKind::Space) => {
                Indentation::Spaces(NonZeroUsize::new(indent.amount()).unwrap())
            }
            Some(IndentKind::Tab) => Indentation::Tabs,
            None => default,
        }
    }

    pub fn width(&self) -> usize {
        match self {
            Indentation::Tabs => TAB_WIDTH.into(),
            Indentation::Spaces(amount) => amount.get(),
        }
    }

    pub fn to_next_ident(self, col: usize) -> String {
        match self {
            Indentation::Tabs => "\t".into(),
            Indentation::Spaces(amount) => {
                let amount = amount.get();
                let rest = col % amount;
                let len = if rest == 0 { amount } else { amount - rest };
                " ".repeat(len)
            }
        }
    }

    pub fn from_width(&self, width: usize) -> String {
        let single_indent_width = self.width();
        let single_indent = match self {
            Indentation::Tabs => "\t".into(),
            Indentation::Spaces(amount) => " ".repeat((*amount).into()),
        };
        single_indent.repeat(width / single_indent_width)
    }
}
