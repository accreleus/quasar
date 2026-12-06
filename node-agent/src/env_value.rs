//! An empty or whitespace-only env value reads as unset: Compose passes an `X=` line of
//! `deploy/.env` through to the agent as "".

pub(crate) fn non_blank<S: AsRef<str>>(raw: Option<S>) -> Option<S> {
    raw.filter(|v| !v.as_ref().trim().is_empty())
}

/// `std::env::var` through [`non_blank`].
pub(crate) fn var(key: &str) -> Option<String> {
    non_blank(std::env::var(key).ok())
}

#[cfg(test)]
mod tests {
    use super::non_blank;

    #[test]
    fn blank_is_unset_and_a_value_is_untouched() {
        assert_eq!(non_blank::<&str>(None), None);
        assert_eq!(non_blank(Some("")), None);
        assert_eq!(non_blank(Some(" \t")), None);
        assert_eq!(non_blank(Some(" 4 ")), Some(" 4 "));
    }
}
