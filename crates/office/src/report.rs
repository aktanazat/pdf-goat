//! What a conversion could not draw, said once per kind with a count.

use serde_json::Value;

#[derive(Clone, Debug, Default)]
pub struct Warnings {
    list: Vec<(String, usize)>,
}

impl Warnings {
    /// Records `message`; a message noted again counts up instead of repeating.
    pub fn note(&mut self, message: &str) {
        match self.list.iter_mut().find(|(known, _)| known == message) {
            Some((_, count)) => *count += 1,
            None => self.list.push((message.to_owned(), 1)),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn extend(&mut self, other: Warnings) {
        for (message, count) in other.list {
            match self.list.iter_mut().find(|(known, _)| *known == message) {
                Some((_, known)) => *known += count,
                None => self.list.push((message, count)),
            }
        }
    }

    /// Each message, with how many times it happened when more than once.
    pub fn to_json(&self) -> Value {
        Value::Array(
            self.list
                .iter()
                .map(|(message, count)| {
                    Value::from(if *count > 1 {
                        format!("{message} ({count} times)")
                    } else {
                        message.clone()
                    })
                })
                .collect(),
        )
    }
}
