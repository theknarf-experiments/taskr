//! Rendering [`ParseError`]s as ariadne reports: the filter, the offending part underlined, the
//! message and a hint.

use ariadne::{CharSet, Color, Config, IndexType, Label, Report, ReportKind, Source};

use crate::ParseError;

/// The name the reports give the filter's source.
const SOURCE_NAME: &str = "filter";

/// Render `errors` for the filter `src` as plain text (no colors; ASCII box drawing), for logs,
/// JSON output and tests.
pub fn render(src: &str, errors: &[ParseError]) -> String {
    render_with(src, errors, false)
}

/// Render `errors` for the filter `src` with colors and Unicode box drawing, for terminals.
pub fn render_color(src: &str, errors: &[ParseError]) -> String {
    render_with(src, errors, true)
}

fn render_with(src: &str, errors: &[ParseError], color: bool) -> String {
    let config = Config::default()
        .with_color(color)
        .with_char_set(if color {
            CharSet::Unicode
        } else {
            CharSet::Ascii
        })
        .with_index_type(IndexType::Byte);
    let mut out = Vec::new();
    for error in errors {
        let span = error.span.start.min(src.len())..error.span.end.min(src.len());
        let mut report = Report::build(ReportKind::Error, (SOURCE_NAME, span.clone()))
            .with_config(config)
            .with_message(&error.message)
            .with_label(
                Label::new((SOURCE_NAME, span))
                    .with_message(&error.label)
                    .with_color(Color::Red),
            );
        if let Some(help) = &error.help {
            report = report.with_help(help);
        }
        report
            .finish()
            .write((SOURCE_NAME, Source::from(src)), &mut out)
            .expect("writing to a Vec can't fail");
    }
    String::from_utf8_lossy(&out).into_owned()
}
