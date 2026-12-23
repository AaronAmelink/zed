use std::collections::VecDeque;

use crate::state::Register;

const MAX_YANKS: usize = 10;
const MAX_YANK_BYTES: usize = 1024 * 1024;

/// The most recent distinct yanks, newest first.
#[derive(Default)]
pub(crate) struct YankHistory {
    yanks: VecDeque<Register>,
}

impl YankHistory {
    pub(crate) fn record(&mut self, yank: &Register) {
        if yank.text.is_empty() || yank.text.len() > MAX_YANK_BYTES {
            return;
        }
        self.yanks.retain(|previous| previous.text != yank.text);
        self.yanks.push_front(yank.clone());
        self.yanks.truncate(MAX_YANKS);
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Register> {
        self.yanks.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(history: &YankHistory) -> Vec<String> {
        history.iter().map(|yank| yank.text.to_string()).collect()
    }

    fn record(history: &mut YankHistory, text: impl Into<String>) {
        history.record(&Register::from(text.into()));
    }

    #[test]
    fn test_keeps_distinct_yanks_newest_first() {
        let mut history = YankHistory::default();
        for text in ["one", "two", "one", ""] {
            record(&mut history, text);
        }
        assert_eq!(texts(&history), ["one", "two"]);

        for number in 0..MAX_YANKS {
            record(&mut history, number.to_string());
        }
        assert_eq!(
            texts(&history),
            ["9", "8", "7", "6", "5", "4", "3", "2", "1", "0"]
        );
    }

    #[test]
    fn test_skips_oversized_yanks() {
        let mut history = YankHistory::default();
        record(&mut history, "a".repeat(MAX_YANK_BYTES));
        record(&mut history, "b".repeat(MAX_YANK_BYTES + 1));
        assert_eq!(history.iter().count(), 1);
    }
}
