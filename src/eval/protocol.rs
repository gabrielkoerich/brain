//! The prompts a published benchmark grades answer accuracy with, for `brain eval judge --protocol`.
//! Each constant is its source's text byte for byte, and `tests/fixtures/judge/` holds the copy a
//! test compares it with, beside its licence. No prompt here is reworded, shortened or corrected

use std::fmt::Write as _;

use anyhow::{Result, bail};
use clap::ValueEnum;

/// Whose prompts answer and grade a report
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Protocol {
    /// brain's own answer and grade prompts, for any report
    Brain,
    /// `LongMemEval`'s answer prompt and its grading prompt per question type, for its own report
    #[value(name = "longmemeval")]
    LongMemEval,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Self::Brain => "brain",
            Self::LongMemEval => "longmemeval",
        }
    }
}

/// `data/locomo10.json`: 10 conversations, 272 sessions and 1,986 questions
pub const LOCOMO_SHA256: &str = "79fa87e90f04081343b8c8debecb80a9a6842b76a7aa537dc9fdf651ea698ff4";
/// `longmemeval_s` from the `xiaowu0162/longmemeval` dataset: 500 questions and 25,112 sessions
pub const LONGMEMEVAL_SHA256: &str =
    "08d8dad4be43ee2049a22ff5674eb86725d0ce5ff434cde2627e5e8e7e117894";
/// What leads a `LongMemEval` session's title, before its date
pub const LONGMEMEVAL_TITLE: &str = "Chat on ";

/// The session's date as the dataset writes it, from a title `longmemeval::sessions` wrote
pub fn title_date(title: &str) -> &str {
    title.strip_prefix(LONGMEMEVAL_TITLE).unwrap_or(title)
}

/// The answer prompt of `LongMemEval`'s retrieval runs without chain-of-note and without fact
/// expansion. Source: xiaowu0162/LongMemEval, `src/generation/run_generation.py`,
/// line 57, commit 9e0b455f4ef0e2ab8f2e582289761153549043fc, MIT
pub const LONGMEMEVAL_ANSWER: &str = r"I will give you several history chats between you and a user. Please answer the question based on the relevant chat history.


History Chats:

{}

Current Date: {}
Question: {}
Answer:";

/// The grading prompt of single-session-user, single-session-assistant and multi-session
/// questions. Source: xiaowu0162/LongMemEval, `src/evaluation/evaluate_qa.py`,
/// line 27, commit 9e0b455f4ef0e2ab8f2e582289761153549043fc, MIT
pub const LONGMEMEVAL_GRADE: &str = r"I will give you a question, a correct answer, and a response from a model. Please answer yes if the response contains the correct answer. Otherwise, answer no. If the response is equivalent to the correct answer or contains all the intermediate steps to get the correct answer, you should also answer yes. If the response only contains a subset of the information required by the answer, answer no. 

Question: {}

Correct Answer: {}

Model Response: {}

Is the model response correct? Answer yes or no only.";

/// The grading prompt of temporal-reasoning questions, which forgives a count that is off by one.
/// Source: xiaowu0162/LongMemEval, `src/evaluation/evaluate_qa.py`, line 30, commit
/// 9e0b455f4ef0e2ab8f2e582289761153549043fc, MIT
pub const LONGMEMEVAL_GRADE_TEMPORAL: &str = r"I will give you a question, a correct answer, and a response from a model. Please answer yes if the response contains the correct answer. Otherwise, answer no. If the response is equivalent to the correct answer or contains all the intermediate steps to get the correct answer, you should also answer yes. If the response only contains a subset of the information required by the answer, answer no. In addition, do not penalize off-by-one errors for the number of days. If the question asks for the number of days/weeks/months, etc., and the model makes off-by-one errors (e.g., predicting 19 days when the answer is 18), the model's response is still correct. 

Question: {}

Correct Answer: {}

Model Response: {}

Is the model response correct? Answer yes or no only.";

/// The grading prompt of knowledge-update questions. Source: xiaowu0162/LongMemEval,
/// `src/evaluation/evaluate_qa.py`, line 33, commit
/// 9e0b455f4ef0e2ab8f2e582289761153549043fc, MIT
pub const LONGMEMEVAL_GRADE_UPDATE: &str = r"I will give you a question, a correct answer, and a response from a model. Please answer yes if the response contains the correct answer. Otherwise, answer no. If the response contains some previous information along with an updated answer, the response should be considered as correct as long as the updated answer is the required answer.

Question: {}

Correct Answer: {}

Model Response: {}

Is the model response correct? Answer yes or no only.";

/// The grading prompt of single-session-preference questions, whose gold answer is a rubric.
/// Source: xiaowu0162/LongMemEval, `src/evaluation/evaluate_qa.py`, line 36, commit
/// 9e0b455f4ef0e2ab8f2e582289761153549043fc, MIT
pub const LONGMEMEVAL_GRADE_PREFERENCE: &str = r"I will give you a question, a rubric for desired personalized response, and a response from a model. Please answer yes if the response satisfies the desired response. Otherwise, answer no. The model does not need to reflect all the points in the rubric. The response is correct as long as it recalls and utilizes the user's personal information correctly.

Question: {}

Rubric: {}

Model Response: {}

Is the model response correct? Answer yes or no only.";

/// The grading prompt of a question whose id holds `_abs`, whatever its type. Source:
/// xiaowu0162/LongMemEval, `src/evaluation/evaluate_qa.py`, line 41, commit
/// 9e0b455f4ef0e2ab8f2e582289761153549043fc, MIT
pub const LONGMEMEVAL_GRADE_ABSTENTION: &str = r"I will give you an unanswerable question, an explanation, and a response from a model. Please answer yes if the model correctly identifies the question as unanswerable. The model could say that the information is incomplete, or some other information is given but the asked information is not.

Question: {}

Explanation: {}

Model Response: {}

Does the model correctly identify the question as unanswerable? Answer yes or no only.";

/// What an answer says when it gives none. `refuses` looks for these in lower case
const REFUSALS: [&str; 36] = [
    "i don't know",
    "i do not know",
    "not specified",
    "not mentioned",
    "not stated",
    "not provided",
    "not given",
    "not available",
    "no information",
    "no mention",
    "not enough information",
    "insufficient information",
    "do not mention",
    "does not mention",
    "don't mention",
    "doesn't mention",
    "do not say",
    "does not say",
    "do not state",
    "does not state",
    "do not specify",
    "does not specify",
    "do not contain",
    "does not contain",
    "do not hold",
    "does not hold",
    "do not include",
    "does not include",
    "do not provide",
    "does not provide",
    "do not indicate",
    "does not indicate",
    "cannot be determined",
    "can't be determined",
    "cannot determine",
    "unable to determine",
];

/// Puts each value where its mark stands. The marks come in the template's order and each value
/// goes in once, so a mark inside a question or an answer stays as it is
fn fill(template: &str, slots: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    for (mark, value) in slots {
        if let Some((before, after)) = rest.split_once(mark) {
            out.push_str(before);
            out.push_str(value);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// sessions sorted by their date, each under its number and date. `sessions` holds each one's date
/// and content
pub fn longmemeval_history(sessions: &[(&str, &str)]) -> String {
    let mut sorted = sessions.to_vec();
    sorted.sort_by_key(|(date, _)| *date);
    let mut out = String::new();
    for ((date, content), number) in sorted.iter().zip(1_usize..) {
        let _ = write!(
            out,
            "\n### Session {number}:\nSession Date: {date}\nSession Content:\n\n{content}\n"
        );
    }
    out
}

/// The answer prompt as `run_generation.py` formats it (line 280): the history, the question's
/// date, then the question
pub fn longmemeval_answer(history: &str, question_date: &str, question: &str) -> String {
    fill(
        LONGMEMEVAL_ANSWER,
        &[("{}", history), ("{}", question_date), ("{}", question)],
    )
}

/// The grading prompt `get_anscheck_prompt` picks in `evaluate_qa.py` (lines 24 to 43): by the
/// question's type, or the abstention one when its id holds `_abs`
pub fn longmemeval_grade(
    kind: &str,
    id: &str,
    question: &str,
    gold: &str,
    answer: &str,
) -> Result<String> {
    let template = if id.contains("_abs") {
        LONGMEMEVAL_GRADE_ABSTENTION
    } else {
        match kind {
            "single-session-user" | "single-session-assistant" | "multi-session" => {
                LONGMEMEVAL_GRADE
            }
            "temporal-reasoning" => LONGMEMEVAL_GRADE_TEMPORAL,
            "knowledge-update" => LONGMEMEVAL_GRADE_UPDATE,
            "single-session-preference" => LONGMEMEVAL_GRADE_PREFERENCE,
            other => bail!("LongMemEval has no grading prompt for the question type {other}"),
        }
    };
    Ok(fill(
        template,
        &[("{}", question), ("{}", gold), ("{}", answer)],
    ))
}

/// The grade in a reply, as `evaluate_qa.py` reads it (line 113): right when it holds `yes`
pub fn longmemeval_label(reply: &str) -> bool {
    reply.to_lowercase().contains("yes")
}

/// Whether an answer says it has none: `unknown`, or that the context does not hold it. A guess at
/// the reader's intent from its words, for the share of refusals a run reports
pub fn refuses(answer: &str) -> bool {
    let text = answer.to_lowercase().replace('’', "'");
    let bare = text.trim_matches(|c: char| !c.is_alphanumeric());
    bare.strip_prefix("unknown")
        .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
        || REFUSALS.iter().any(|phrase| text.contains(phrase))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;

    /// The text of a fixture after its header line, which names the source and the licence
    fn copied(file: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/judge")
            .join(file);
        let text = fs::read_to_string(&path).unwrap();
        let (header, prompt) = text.split_once('\n').unwrap();
        assert!(header.starts_with("Source: "), "{header}");
        assert!(header.contains("Licence: "), "{header}");
        prompt.to_string()
    }

    #[test]
    fn the_longmemeval_answer_prompt_is_the_source_byte_for_byte() {
        assert_eq!(LONGMEMEVAL_ANSWER, copied("longmemeval-answer.txt"));
        assert!(!LONGMEMEVAL_ANSWER.contains("step by step"));
    }

    #[test]
    fn the_longmemeval_standard_grading_prompt_is_the_source_byte_for_byte() {
        assert_eq!(LONGMEMEVAL_GRADE, copied("longmemeval-grade-standard.txt"));
    }

    #[test]
    fn the_longmemeval_temporal_grading_prompt_is_the_source_byte_for_byte() {
        assert_eq!(
            LONGMEMEVAL_GRADE_TEMPORAL,
            copied("longmemeval-grade-temporal.txt")
        );
    }

    #[test]
    fn the_longmemeval_knowledge_update_grading_prompt_is_the_source_byte_for_byte() {
        assert_eq!(
            LONGMEMEVAL_GRADE_UPDATE,
            copied("longmemeval-grade-knowledge-update.txt")
        );
    }

    #[test]
    fn the_longmemeval_preference_grading_prompt_is_the_source_byte_for_byte() {
        assert_eq!(
            LONGMEMEVAL_GRADE_PREFERENCE,
            copied("longmemeval-grade-preference.txt")
        );
    }

    #[test]
    fn the_longmemeval_abstention_grading_prompt_is_the_source_byte_for_byte() {
        assert_eq!(
            LONGMEMEVAL_GRADE_ABSTENTION,
            copied("longmemeval-grade-abstention.txt")
        );
    }

    #[test]
    fn longmemeval_picks_the_grading_prompt_by_type_and_abstention_by_id() {
        let head = |template: &str| template.split_once("{}").unwrap().0.to_string();
        for (kind, template) in [
            ("single-session-user", LONGMEMEVAL_GRADE),
            ("single-session-assistant", LONGMEMEVAL_GRADE),
            ("multi-session", LONGMEMEVAL_GRADE),
            ("temporal-reasoning", LONGMEMEVAL_GRADE_TEMPORAL),
            ("knowledge-update", LONGMEMEVAL_GRADE_UPDATE),
            ("single-session-preference", LONGMEMEVAL_GRADE_PREFERENCE),
        ] {
            let prompt = longmemeval_grade(kind, "q1", "Q?", "gold", "reply").unwrap();
            assert!(prompt.starts_with(&head(template)), "{kind}: {prompt}");
            assert_eq!(
                prompt,
                template
                    .replacen("{}", "Q?", 1)
                    .replacen("{}", "gold", 1)
                    .replacen("{}", "reply", 1),
                "{kind}"
            );
            let abstention = longmemeval_grade(kind, "q1_abs", "Q?", "gold", "reply").unwrap();
            assert!(
                abstention.starts_with(&head(LONGMEMEVAL_GRADE_ABSTENTION)),
                "{kind}: {abstention}"
            );
        }
        assert!(LONGMEMEVAL_GRADE_TEMPORAL.contains("off-by-one"));
        assert!(!LONGMEMEVAL_GRADE.contains("off-by-one"));
        assert!(LONGMEMEVAL_GRADE_UPDATE.contains("updated answer"));
        assert!(LONGMEMEVAL_GRADE_PREFERENCE.contains("Rubric: {}"));
        assert!(LONGMEMEVAL_GRADE_ABSTENTION.contains("Explanation: {}"));
        let err = longmemeval_grade("other", "q1", "Q?", "gold", "reply").unwrap_err();
        assert!(err.to_string().contains("other"), "{err:#}");
    }

    #[test]
    fn the_longmemeval_answer_prompt_holds_the_sessions_by_date_and_the_question_date() {
        let history = longmemeval_history(&[
            ("2023/05/22 (Mon) 14:05", "second"),
            ("2023/05/20 (Sat) 02:21", "first"),
        ]);
        assert_eq!(
            history,
            "\n### Session 1:\nSession Date: 2023/05/20 (Sat) 02:21\nSession Content:\n\nfirst\n\n### Session 2:\nSession Date: 2023/05/22 (Mon) 14:05\nSession Content:\n\nsecond\n"
        );
        let prompt = longmemeval_answer(&history, "2023/05/30 (Tue) 23:40", "Which marathon?");
        assert_eq!(
            prompt,
            format!(
                "I will give you several history chats between you and a user. Please answer the question based on the relevant chat history.\n\n\nHistory Chats:\n\n{history}\n\nCurrent Date: 2023/05/30 (Tue) 23:40\nQuestion: Which marathon?\nAnswer:"
            )
        );
    }

    #[test]
    fn the_longmemeval_label_is_yes_anywhere_in_the_reply() {
        assert!(longmemeval_label("yes"));
        assert!(longmemeval_label("Yes."));
        assert!(!longmemeval_label("no"));
        assert!(!longmemeval_label("No, it names another city."));
    }

    #[test]
    fn a_refusal_is_unknown_or_a_statement_that_the_context_does_not_hold_the_answer() {
        for answer in [
            "unknown",
            "Unknown.",
            "\"unknown\"",
            "Unknown. The excerpts cover only her move.",
            "The excerpts do not mention when Caroline moved.",
            "I don't know",
            "I don’t know.",
            "Not specified in the conversation",
            "The memories do not contain this information.",
            "There is no information about her job in the chat history.",
            "It cannot be determined from the context.",
        ] {
            assert!(refuses(answer), "{answer}");
        }
        for answer in [
            "7 May 2023",
            "Likely yes",
            "Likely no, she wants to be a counselor",
            "An unknown artist's painting",
            "Sweden",
            "",
        ] {
            assert!(!refuses(answer), "{answer}");
        }
    }
}
