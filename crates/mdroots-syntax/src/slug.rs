//! GitHub-style heading slugs (github-slugger rules).

use std::collections::{HashMap, HashSet};

use unicode_general_category::{GeneralCategory, get_general_category};

/// Unicode combining mark (general category Mn, Mc or Me). github-slugger
/// keeps these, e.g. the Devanagari virama or a decomposed accent.
fn is_mark(c: char) -> bool {
    matches!(
        get_general_category(c),
        GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
    )
}

/// GitHub heading slug: lowercase, keep alphanumerics, combining marks,
/// `-` and `_`, spaces to `-`, drop everything else.
pub fn github(text: &str) -> String {
    text.trim()
        .chars()
        .flat_map(char::to_lowercase)
        .filter_map(|c| match c {
            ' ' => Some('-'),
            '-' | '_' => Some(c),
            c if c.is_alphanumeric() || is_mark(c) => Some(c),
            _ => None,
        })
        .collect()
}

/// `base`, or `base-1`, `base-2`, … if taken; records the result in `used`.
pub fn unique(base: &str, used: &mut HashSet<String>) -> String {
    let slug = if used.contains(base) {
        (1..)
            .map(|n| format!("{base}-{n}"))
            .find(|s| !used.contains(s))
            .expect("unbounded counter")
    } else {
        base.to_owned()
    };
    used.insert(slug.clone());
    slug
}

/// Amortized O(1) duplicate-slug generator matching [`unique`] exactly.
#[derive(Default)]
pub(crate) struct Slugger {
    /// Every issued slug is a key; its value is the next suffix `n` to probe
    /// when that slug is requested again as a base.
    next: HashMap<String, usize>,
}

impl Slugger {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn unique(&mut self, base: &str) -> String {
        let Some(&start) = self.next.get(base) else {
            self.next.insert(base.to_owned(), 1);
            return base.to_owned();
        };
        let mut n = start;
        let slug = loop {
            let candidate = format!("{base}-{n}");
            n += 1;
            if !self.next.contains_key(&candidate) {
                break candidate;
            }
        };
        if let Some(slot) = self.next.get_mut(base) {
            *slot = n;
        }
        self.next.insert(slug.clone(), 1);
        slug
    }
}
