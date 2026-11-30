//! A company's name as two names are compared: a post's company and a followed company are the
//! same company when their names read the same without case, punctuation or the company form
//! ("Cafeteket ApS" is "Cafeteket").

/// The company forms left out of a name: Danish ones, then the usual English and German ones.
const COMPANY_FORMS: [&str; 14] = [
    "aps", "a/s", "as", "ivs", "i/s", "k/s", "p/s", "smba", "amba", "ltd", "limited", "inc", "gmbh", "ab",
];

/// name as it is compared: lower case, words only, without a company form at its end.
pub fn compared(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut words: Vec<&str> = lower
        .split(|c: char| c.is_whitespace() || c == ',' || c == '.')
        .filter(|word| !word.is_empty())
        .collect();
    while words.len() > 1 && words.last().is_some_and(|word| COMPANY_FORMS.contains(word)) {
        words.pop();
    }
    words
        .iter()
        .map(|word| {
            word.chars()
                .filter(|c| c.is_alphanumeric() || *c == '&')
                .collect::<String>()
        })
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether two companies' names are the same company's.
pub fn same_company(a: &str, b: &str) -> bool {
    let a = compared(a);
    !a.is_empty() && a == compared(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn company_forms_case_and_punctuation_are_left_out() {
        assert_eq!(compared("Cafeteket ApS"), "cafeteket");
        assert_eq!(compared("  EPHORT A/S. "), "ephort");
        assert_eq!(compared("Webto.dk"), "webto dk");
        assert!(same_company("Zeuthen", "zeuthen ivs"));
        assert!(same_company("SC Web, ApS", "sc web"));
    }

    #[test]
    fn different_names_and_empty_ones_are_not_the_same() {
        assert!(!same_company("Cafeteket", "Cafe Teket Nord"));
        assert!(!same_company("", ""));
        // A name that is only a company form keeps it.
        assert_eq!(compared("AS"), "as");
    }
}
