//! Which log lines `dip logs` shows.

/// A line passes when it has a word of any chosen category (`--errors`,
/// `--warn`, …) and, if `--grep` was given, its text as well.
///
/// `--grep` used to be one more word in the category list, so `--grep api
/// --errors` showed every error and every line that mentions api, rather than
/// the errors that mention api. It narrows now; the categories still widen
/// each other (`--errors --warn` is errors or warnings).
#[derive(Debug, Clone, Default)]
pub struct LogFilter {
    /// `--grep`, lowercased.
    pattern: Option<String>,
    /// The words of every chosen category, lowercased.
    any_of: Vec<String>,
}

impl LogFilter {
    pub fn new(pattern: Option<&str>, any_of: impl IntoIterator<Item = String>) -> Self {
        Self {
            pattern: pattern.filter(|p| !p.is_empty()).map(|p| p.to_lowercase()),
            any_of: any_of.into_iter().map(|w| w.to_lowercase()).collect(),
        }
    }

    /// Nothing to filter on: every line passes.
    pub fn is_empty(&self) -> bool {
        self.pattern.is_none() && self.any_of.is_empty()
    }

    pub fn matches(&self, line: &str) -> bool {
        if self.is_empty() {
            return true;
        }
        let line = line.to_lowercase();
        self.pattern.as_ref().is_none_or(|p| line.contains(p))
            && (self.any_of.is_empty() || self.any_of.iter().any(|w| line.contains(w)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn errors() -> Vec<String> {
        vec!["error".into(), "fatal".into()]
    }

    #[test]
    fn grep_narrows_the_categories_instead_of_adding_to_them() {
        let filter = LogFilter::new(Some("api"), errors());

        assert!(filter.matches("api | ERROR: connection refused"));
        assert!(!filter.matches("web | ERROR: connection refused"));
        assert!(!filter.matches("api | GET /health 200"));
    }

    #[test]
    fn categories_widen_each_other() {
        let filter = LogFilter::new(None, ["error".to_string(), "warn".to_string()]);

        assert!(filter.matches("Error: x"));
        assert!(filter.matches("WARN y"));
        assert!(!filter.matches("info z"));
    }

    #[test]
    fn grep_alone_is_a_case_insensitive_substring() {
        let filter = LogFilter::new(Some("Timeout"), Vec::new());

        assert!(filter.matches("upstream TIMEOUT after 5s"));
        assert!(!filter.matches("ok"));
    }

    #[test]
    fn no_filter_lets_everything_through() {
        let filter = LogFilter::new(Some(""), Vec::new());

        assert!(filter.is_empty());
        assert!(filter.matches("anything"));
    }
}
