//! Shared prose guidance for Code2book writers. Do not prime cold readers,
//! technical reviewers or the question router with the author's examples.
pub(super) const STYLE: &str = include_str!("author.md");

pub(super) fn revision_prompt(role: &str, task: &str) -> String {
    match role {
        "book_lesson_revision"
        | "book_plain_opening"
        | "book_explanation_lead"
        | "book_teaching_repair"
        | "book_conflict_repair"
        | "book_lesson_iteration" => {
            format!("{STYLE}\n{task}")
        }
        _ => task.to_owned(),
    }
}

#[test]
fn writing_advice_is_private_to_the_author() {
    for role in [
        "book_plain_opening",
        "book_lesson_revision",
        "book_explanation_lead",
        "book_teaching_repair",
        "book_conflict_repair",
        "book_lesson_iteration",
    ] {
        let prompt = revision_prompt(role, "只改一句");
        assert!(prompt.starts_with(STYLE));
        assert!(prompt.ends_with("只改一句"));
    }
    for role in [
        "book_focus_review",
        "book_terms_review",
        "book_opening_payoff",
        "new_role",
    ] {
        assert_eq!(revision_prompt(role, "只读"), "只读");
    }
}
