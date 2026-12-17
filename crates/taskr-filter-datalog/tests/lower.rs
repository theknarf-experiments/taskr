//! Lowering filters to Datalog: the exact rules for each kind of term.

use taskr_filter::parse;
use taskr_filter_datalog::{explain, lower, quote, schema};

fn rules(filter: &str) -> Vec<String> {
    let f = parse(filter).unwrap_or_else(|e| panic!("{filter}: {e:?}"));
    lower(&f, "m").rules
}

#[test]
fn empty_filter_is_every_task() {
    assert_eq!(rules(""), ["m(T) :- task(T, _, _, _, _)."]);
}

#[test]
fn single_values_are_inline() {
    assert_eq!(
        rules("status:todo tag:backend category:active ready:true"),
        [concat!(
            "m(T) :- task(T, _, _, _, _), task(T, _, _, \"todo\", _), tag(T, \"backend\"), ",
            "category_of(T, \"active\"), ready(T)."
        )]
    );
}

#[test]
fn negated_atoms_are_inline() {
    assert_eq!(
        rules("-tag:blocked -ready:true blocked:false -assignee:none"),
        [concat!(
            "m(T) :- task(T, _, _, _, _), !tag(T, \"blocked\"), !ready(T), !blocked(T), ",
            "assignee(T, _)."
        )]
    );
}

#[test]
fn comma_lists_become_helpers() {
    assert_eq!(
        rules("status:todo,doing -tag:a,b"),
        [
            "m_0(T) :- task(T, _, _, _, _), task(T, _, _, \"todo\", _).",
            "m_0(T) :- task(T, _, _, _, _), task(T, _, _, \"doing\", _).",
            "m_1(T) :- task(T, _, _, _, _), tag(T, \"a\").",
            "m_1(T) :- task(T, _, _, _, _), tag(T, \"b\").",
            "m(T) :- task(T, _, _, _, _), m_0(T), !m_1(T).",
        ]
    );
}

#[test]
fn negated_conjunctions_become_helpers() {
    assert_eq!(
        rules("-assignee:me"),
        [
            "m_0(T) :- task(T, _, _, _, _), assignee(T, A1), me(A1).",
            "m(T) :- task(T, _, _, _, _), !m_0(T).",
        ]
    );
}

#[test]
fn comparisons() {
    assert_eq!(
        rules("priority:>5"),
        ["m(T) :- task(T, _, _, _, _), priority(T, Pr1), Pr1 > 5."]
    );
    assert_eq!(
        rules("priority:none"),
        ["m(T) :- task(T, _, _, _, _), !priority(T, _)."]
    );
    // A date is a whole day: before 2027-01-01 starts / within that day.
    assert_eq!(
        rules("due:<2027-01-01"),
        ["m(T) :- task(T, _, _, _, _), deadline(T, D1), D1 < 1798761600000."]
    );
    assert_eq!(
        rules("due:2027-01-01"),
        [concat!(
            "m(T) :- task(T, _, _, _, _), deadline(T, D1), D1 >= 1798761600000, ",
            "D1 < 1798848000000."
        )]
    );
    assert_eq!(
        rules("due:<now+7d"),
        ["m(T) :- task(T, _, _, _, _), deadline(T, D1), now(N2), D1 < N2 + 604800000."]
    );
    assert_eq!(
        rules("created:>=today-1d"),
        [concat!(
            "m(T) :- task(T, _, _, _, _), task(T, _, _, _, C1), now(N2), ",
            "C1 >= N2 - N2 % 86400000 - 86400000."
        )]
    );
}

#[test]
fn people() {
    assert_eq!(
        rules("assignee:me"),
        ["m(T) :- task(T, _, _, _, _), assignee(T, A1), me(A1)."]
    );
    assert_eq!(
        rules(r#"assignee:"Ada \"L\"""#),
        [r#"m(T) :- task(T, _, _, _, _), assignee(T, "Ada \"L\"")."#]
    );
    assert_eq!(
        rules("claimed_by:me"),
        ["m(T) :- task(T, _, _, _, _), claim(T, B1, U2), now(N3), U2 > N3, me(B1)."]
    );
    assert_eq!(
        rules("project:TSK"),
        ["m(T) :- task(T, _, _, _, _), task(T, P1, _, _, _), project(P1, _, \"TSK\")."]
    );
}

#[test]
fn text_searches_title_and_description() {
    assert_eq!(
        rules("Login"),
        [
            "m_0(T) :- task(T, _, _, _, _), task(T, _, Title1, _, _), contains(to_lower(Title1), \"login\") = 1.",
            "m_0(T) :- task(T, _, _, _, _), desc(T, Desc2), contains(to_lower(Desc2), \"login\") = 1.",
            "m(T) :- task(T, _, _, _, _), m_0(T).",
        ]
    );
}

#[test]
fn program_declares_what_it_reads() {
    let program = explain(&parse("tag:x ready:true").unwrap());
    assert_eq!(
        program,
        "\
.in
.decl ready(t: string)
.decl tag(t: string, tag: string)
.decl task(t: string, p: string, title: string, status: string, created: number)
.out
.decl matches(t: string)
.rule
matches(T) :- task(T, _, _, _, _), tag(T, \"x\"), ready(T).
"
    );
}

#[test]
fn quoting() {
    assert_eq!(quote("a\"b\\c\nd"), r#""a\"b\\c\nd""#);
}

#[test]
fn schema_is_consistent() {
    for r in schema::all() {
        assert!(r.arity() <= 5, "{} is wide", r.name);
        assert_eq!(schema::find(r.name), Some(r));
    }
}
