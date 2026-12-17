//! Lowering taskr's filter shorthand ([`taskr_filter::Filter`]) to Datalog rules over taskr's
//! relations ([`schema`]), in dep2's dialect. The output is what `taskr list --explain` prints
//! and what the engine runs; this crate has no engine dependency.
//!
//! A filter becomes one output relation of task URLs, `NAME(t: string)`:
//!
//! ```text
//! .in
//! .decl task(t: string, p: string, title: string, status: string, created: number)
//! .decl tag(t: string, tag: string)
//! .decl ready(t: string)
//! .out
//! .decl matches(t: string)
//! .printsize
//! .decl matches_0(t: string)
//! .rule
//! matches_0(T) :- task(T, _, _, _, _), task(T, _, _, "todo", _).
//! matches_0(T) :- task(T, _, _, _, _), task(T, _, _, "doing", _).
//! matches(T) :- task(T, _, _, _, _), matches_0(T), !tag(T, "blocked"), ready(T).
//! ```
//!
//! for `status:todo,doing -tag:blocked ready:true`. Each term is one condition on `T`:
//!
//! - A positive term with a single value is written inline; so is a negated one whose value
//!   is a single atom (`!tag(T, "blocked")`).
//! - Anything else (a comma list, which is an OR; a negated conjunction) gets a helper relation
//!   `NAME_i` with one rule per value, and the main rule uses `NAME_i(T)` or `!NAME_i(T)`.
//!
//! Every rule starts with `task(T, …)`, so negation is always safe and stratifies.
//!
//! The rows carry only the URL: the columns a list or table shows are read from the task
//! documents by URL (taskr-query does this), which keeps every lowered rule narrow. dep2 runs
//! rules wider than 7 columns (or joins carrying more than 4) in a different row layout, and a
//! live query must use the same layout as the program it attaches to.
//!
//! The semantics are those documented in [`taskr_filter`]; `now(ms)` and `me(name)` are facts
//! the caller supplies.

pub mod schema;

use std::collections::BTreeSet;
use std::fmt::Write as _;

use taskr_filter::{Compare, DAY_MS, Filter, Op, Predicate, Term, Time, TimeBase, Who};

use schema::Relation;

/// The default name of a lowered filter's output relation.
pub const DEFAULT_RELATION: &str = "matches";

/// A filter lowered to Datalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lowered {
    /// The output relation: `relation(t: string)`, the URLs of matching tasks.
    pub relation: String,
    /// Helper relations (`relation_i(t: string)`), in order.
    pub helpers: Vec<String>,
    /// The rules, helpers' first, each ending in `.`.
    pub rules: Vec<String>,
    /// The taskr relations the rules read, sorted by name.
    pub inputs: Vec<&'static Relation>,
}

impl Lowered {
    /// A complete dep2 program: `.in` declarations for the relations read, the output relation
    /// under `.out`, the helpers under `.printsize`, and the rules. Valid as a dep2 live query
    /// against an engine that publishes taskr's relations.
    pub fn program(&self) -> String {
        let mut out = String::from(".in\n");
        for input in &self.inputs {
            let _ = writeln!(out, "{}", input.decl());
        }
        let _ = writeln!(out, ".out\n.decl {}(t: string)", self.relation);
        if !self.helpers.is_empty() {
            out.push_str(".printsize\n");
            for helper in &self.helpers {
                let _ = writeln!(out, ".decl {helper}(t: string)");
            }
        }
        out.push_str(".rule\n");
        for rule in &self.rules {
            let _ = writeln!(out, "{rule}");
        }
        out
    }

    /// Just the rules, one per line: what to append to a program that already declares the
    /// inputs, the output and the helpers.
    pub fn rules_text(&self) -> String {
        self.rules.iter().fold(String::new(), |mut out, r| {
            let _ = writeln!(out, "{r}");
            out
        })
    }
}

/// Lower `filter` to rules defining `relation(t: string)`.
///
/// `relation` must be a Datalog identifier (letters, digits, `_`, starting with a letter); it
/// also prefixes the helper relations.
///
/// # Panics
///
/// If `relation` is not an identifier.
pub fn lower(filter: &Filter, relation: &str) -> Lowered {
    assert!(
        is_identifier(relation),
        "`{relation}` is not a Datalog relation name"
    );
    let mut lowering = Lowering {
        relation,
        inputs: BTreeSet::new(),
        helpers: Vec::new(),
        rules: Vec::new(),
    };
    let mut main = Body::new();
    let mut main_lits = Vec::new();
    for term in &filter.terms {
        main_lits.extend(lowering.term(term, &mut main));
    }
    let head = format!("{relation}(T)");
    let rule = main.rule(&head, main_lits);
    lowering.rules.push(rule);
    lowering.inputs.extend(main.inputs);
    let mut inputs: Vec<&'static Relation> = lowering
        .inputs
        .iter()
        .filter_map(|name| schema::find(name))
        .collect();
    inputs.sort_by_key(|r| r.name);
    Lowered {
        relation: relation.to_owned(),
        helpers: lowering.helpers,
        rules: lowering.rules,
        inputs,
    }
}

/// The program [`lower`] gives for `filter` with [`DEFAULT_RELATION`]: what `--explain` shows.
pub fn explain(filter: &Filter) -> String {
    lower(filter, DEFAULT_RELATION).program()
}

/// Whether `s` can name a relation.
pub fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A dep2 string literal for `s`.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

struct Lowering<'a> {
    relation: &'a str,
    inputs: BTreeSet<&'static str>,
    helpers: Vec<String>,
    rules: Vec<String>,
}

/// One literal of a rule body.
#[derive(Debug, Clone)]
struct Lit {
    text: String,
    negated: bool,
    /// A single atom over `T` and constants only, so it can be negated in place.
    simple: bool,
}

impl Lit {
    fn atom(text: String, simple: bool) -> Self {
        Self {
            text,
            negated: false,
            simple,
        }
    }

    fn other(text: String) -> Self {
        Self {
            text,
            negated: false,
            simple: false,
        }
    }

    fn render(&self) -> String {
        if self.negated {
            format!("!{}", self.text)
        } else {
            self.text.clone()
        }
    }
}

/// Builds one rule body: hands out fresh variable names and records the relations used.
struct Body {
    inputs: BTreeSet<&'static str>,
    next_var: usize,
}

impl Body {
    fn new() -> Self {
        Self {
            inputs: BTreeSet::new(),
            next_var: 0,
        }
    }

    fn var(&mut self, prefix: &str) -> String {
        self.next_var += 1;
        format!("{prefix}{}", self.next_var)
    }

    fn uses(&mut self, relation: Relation) -> &'static str {
        self.inputs.insert(relation.name);
        relation.name
    }

    /// `head :- task(T, _, _, _, _), lits.`
    fn rule(&mut self, head: &str, lits: Vec<Lit>) -> String {
        let task = self.uses(schema::TASK);
        let mut rule = format!("{head} :- {task}(T, _, _, _, _)");
        for lit in lits {
            let _ = write!(rule, ", {}", lit.render());
        }
        rule.push('.');
        rule
    }
}

impl Lowering<'_> {
    /// The literals the main rule gets for `term`, defining a helper if needed.
    fn term(&mut self, term: &Term, main: &mut Body) -> Vec<Lit> {
        let mut alternatives = self.alternatives(&term.predicate, main);
        if alternatives.len() == 1 {
            let only = &mut alternatives[0];
            if !term.negated {
                return std::mem::take(only);
            }
            if only.len() == 1 && only[0].simple {
                let mut lit = only.remove(0);
                lit.negated = !lit.negated;
                return vec![lit];
            }
        }
        // A helper relation: one rule per alternative, so the alternatives are ORed.
        let helper = format!("{}_{}", self.relation, self.helpers.len());
        let head = format!("{helper}(T)");
        for lits in alternatives {
            let mut body = Body::new();
            let rule = body.rule(&head, lits);
            self.rules.push(rule);
            self.inputs.extend(body.inputs);
        }
        self.helpers.push(helper.clone());
        vec![Lit {
            text: format!("{helper}(T)"),
            negated: term.negated,
            simple: true,
        }]
    }

    /// The alternatives (ORed) of a predicate, each a conjunction of literals over `T`.
    fn alternatives(&mut self, predicate: &Predicate, body: &mut Body) -> Vec<Vec<Lit>> {
        match predicate {
            Predicate::Status(statuses) => statuses
                .iter()
                .map(|s| {
                    let task = body.uses(schema::TASK);
                    vec![Lit::atom(
                        format!("{task}(T, _, _, {}, _)", quote(&s.value)),
                        true,
                    )]
                })
                .collect(),
            Predicate::Category(categories) => categories
                .iter()
                .map(|c| {
                    let rel = body.uses(schema::CATEGORY_OF);
                    vec![Lit::atom(
                        format!("{rel}(T, {})", quote(c.value.as_str())),
                        true,
                    )]
                })
                .collect(),
            Predicate::Tag(tags) => tags
                .iter()
                .map(|t| {
                    let rel = body.uses(schema::TAG);
                    vec![Lit::atom(format!("{rel}(T, {})", quote(&t.value)), true)]
                })
                .collect(),
            Predicate::Project(keys) => keys
                .iter()
                .map(|k| {
                    let task = body.uses(schema::TASK);
                    let project = body.uses(schema::PROJECT);
                    let p = body.var("P");
                    vec![
                        Lit::other(format!("{task}(T, {p}, _, _, _)")),
                        Lit::other(format!("{project}({p}, _, {})", quote(&k.value))),
                    ]
                })
                .collect(),
            Predicate::Assignee(who) => who
                .iter()
                .map(|w| {
                    let rel = body.uses(schema::ASSIGNEE);
                    match &w.value {
                        Who::Name(name) => {
                            vec![Lit::atom(format!("{rel}(T, {})", quote(name)), true)]
                        }
                        Who::Nobody => vec![Lit {
                            text: format!("{rel}(T, _)"),
                            negated: true,
                            simple: true,
                        }],
                        Who::Me => {
                            let me = body.uses(schema::ME);
                            let a = body.var("A");
                            vec![
                                Lit::other(format!("{rel}(T, {a})")),
                                Lit::other(format!("{me}({a})")),
                            ]
                        }
                    }
                })
                .collect(),
            Predicate::ClaimedBy(who) => who
                .iter()
                .map(|w| {
                    let claim = body.uses(schema::CLAIM);
                    let now = body.uses(schema::NOW);
                    let (by, until, n) = (body.var("B"), body.var("U"), body.var("N"));
                    let mut lits = vec![
                        Lit::other(format!("{claim}(T, {by}, {until})")),
                        Lit::other(format!("{now}({n})")),
                        Lit::other(format!("{until} > {n}")),
                    ];
                    match &w.value {
                        Who::Me => {
                            let me = body.uses(schema::ME);
                            lits.push(Lit::other(format!("{me}({by})")));
                        }
                        // Not produced by the parser; kept total anyway.
                        Who::Nobody => lits.push(Lit::other(format!("{by} != {by}"))),
                        Who::Name(name) => lits.push(Lit::other(format!("{by} = {}", quote(name)))),
                    }
                    lits
                })
                .collect(),
            Predicate::Priority(compares) => compares
                .iter()
                .map(|c| {
                    let rel = body.uses(schema::PRIORITY);
                    match &c.value {
                        Compare::Unset => vec![Lit {
                            text: format!("{rel}(T, _)"),
                            negated: true,
                            simple: true,
                        }],
                        Compare::Op(op, n) => {
                            let p = body.var("Pr");
                            vec![
                                Lit::other(format!("{rel}(T, {p})")),
                                Lit::other(format!("{p} {} {n}", datalog_op(*op))),
                            ]
                        }
                    }
                })
                .collect(),
            Predicate::Due(compares) => compares
                .iter()
                .map(|c| {
                    let rel = body.uses(schema::DEADLINE);
                    match &c.value {
                        Compare::Unset => vec![Lit {
                            text: format!("{rel}(T, _)"),
                            negated: true,
                            simple: true,
                        }],
                        Compare::Op(op, time) => {
                            let d = body.var("D");
                            let mut lits = vec![Lit::other(format!("{rel}(T, {d})"))];
                            lits.extend(time_bounds(&d, *op, time, body));
                            lits
                        }
                    }
                })
                .collect(),
            Predicate::Created(compares) => compares
                .iter()
                .map(|c| {
                    let task = body.uses(schema::TASK);
                    match &c.value {
                        // `created` is always set: `none` matches nothing. The parser rejects
                        // it; lower it faithfully anyway.
                        Compare::Unset => vec![Lit::other("T != T".to_owned())],
                        Compare::Op(op, time) => {
                            let created = body.var("C");
                            let mut lits =
                                vec![Lit::other(format!("{task}(T, _, _, _, {created})"))];
                            lits.extend(time_bounds(&created, *op, time, body));
                            lits
                        }
                    }
                })
                .collect(),
            Predicate::Flag(flag, wanted) => wanted
                .iter()
                .map(|w| {
                    let rel = match flag {
                        taskr_filter::Flag::Ready => schema::READY,
                        taskr_filter::Flag::Blocked => schema::BLOCKED,
                        taskr_filter::Flag::Claimed => schema::CLAIMED,
                        taskr_filter::Flag::Open => schema::OPEN,
                        taskr_filter::Flag::Done => schema::DONE,
                    };
                    let name = body.uses(rel);
                    vec![Lit {
                        text: format!("{name}(T)"),
                        negated: !w.value,
                        simple: true,
                    }]
                })
                .collect(),
            Predicate::Text(text) => {
                // Title or description: two alternatives.
                let needle = quote(&text.value.to_lowercase());
                let task = body.uses(schema::TASK);
                let desc = body.uses(schema::DESC);
                let (title, description) = (body.var("Title"), body.var("Desc"));
                vec![
                    vec![
                        Lit::other(format!("{task}(T, _, {title}, _, _)")),
                        Lit::other(format!("contains(to_lower({title}), {needle}) = 1")),
                    ],
                    vec![
                        Lit::other(format!("{desc}(T, {description})")),
                        Lit::other(format!("contains(to_lower({description}), {needle}) = 1")),
                    ],
                ]
            }
        }
    }
}

fn datalog_op(op: Op) -> &'static str {
    match op {
        Op::Eq => "=",
        Op::Lt => "<",
        Op::Le => "<=",
        Op::Gt => ">",
        Op::Ge => ">=",
    }
}

/// Literals constraining `var` (milliseconds) to `var op time`, as [`Time::bounds`] defines.
fn time_bounds(var: &str, op: Op, time: &Time, body: &mut Body) -> Vec<Lit> {
    // The time's start as an expression: a number, or relative to `now`.
    let (start, mut lits) = match time.base {
        TimeBase::Epoch => (Expr::Number(time.offset), Vec::new()),
        TimeBase::Now | TimeBase::Today => {
            let now = body.uses(schema::NOW);
            let n = body.var("N");
            let base = if time.base == TimeBase::Now {
                n.clone()
            } else {
                format!("{n} - {n} % {DAY_MS}")
            };
            (
                Expr::Relative(base, time.offset),
                vec![Lit::other(format!("{now}({n})"))],
            )
        }
    };
    let end = start.plus(time.width);
    let (lower, upper) = match op {
        Op::Eq => (Some(start), Some(end)),
        Op::Lt => (None, Some(start)),
        Op::Le => (None, Some(end)),
        Op::Gt => (Some(end), None),
        Op::Ge => (Some(start), None),
    };
    if let Some(lower) = lower {
        lits.push(Lit::other(format!("{var} >= {}", lower.render())));
    }
    if let Some(upper) = upper {
        lits.push(Lit::other(format!("{var} < {}", upper.render())));
    }
    lits
}

/// A millisecond value: a constant, or `base + offset` for a base relative to `now`.
#[derive(Debug, Clone)]
enum Expr {
    Number(i64),
    Relative(String, i64),
}

impl Expr {
    fn plus(&self, ms: i64) -> Self {
        match self {
            Self::Number(n) => Self::Number(n.saturating_add(ms)),
            Self::Relative(base, offset) => Self::Relative(base.clone(), offset.saturating_add(ms)),
        }
    }

    fn render(&self) -> String {
        match self {
            Self::Number(n) => n.to_string(),
            Self::Relative(base, 0) => base.clone(),
            Self::Relative(base, offset) if *offset < 0 => {
                format!("{base} - {}", offset.unsigned_abs())
            }
            Self::Relative(base, offset) => format!("{base} + {offset}"),
        }
    }
}
