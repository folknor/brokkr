//! `join_wrapped_use`.

use super::*;

#[test]
fn join_wrapped_use_matches_across_lines() {
    let mut r = rs(rule("use tracing::.*warn"));
    r.join_wrapped_use = true;
    // The wrapped import is caught and reported at the `use` line (1).
    let src = "use tracing::{\n    info,\n    warn,\n};\n";
    assert_eq!(run(r, src), vec![(1, "r".into())]);
}

#[test]
fn join_wrapped_use_single_line_still_matches() {
    let mut r = rs(rule("use tracing::"));
    r.join_wrapped_use = true;
    assert_eq!(run(r, "use tracing::info;\n"), vec![(1, "r".into())]);
}

#[test]
fn join_wrapped_use_marker_on_any_statement_line_suppresses() {
    let mut r = rs(rule("use tracing::.*warn"));
    r.join_wrapped_use = true;
    r.allow_marker = Some("import-ok".into());
    // Marker on the closing line of the wrapped statement still suppresses.
    let src = "use tracing::{\n    info,\n    warn,\n}; // import-ok\n";
    assert!(run(r, src).is_empty());
}

#[test]
fn join_wrapped_use_anchors_above_to_first_line() {
    let mut r = rs(rule("use tracing::.*warn"));
    r.join_wrapped_use = true;
    // The marker one line above the `use` opener is inside a 1-line
    // above-window anchored to the statement's first physical line.
    r.except_above = Some(win(1, "allow-import"));
    let src = "// allow-import\nuse tracing::{\n    warn,\n};\n";
    assert!(run(r, src).is_empty());
}

#[test]
fn join_wrapped_use_anchors_below_to_last_line() {
    let mut r = rs(rule("use tracing::.*warn"));
    r.join_wrapped_use = true;
    // The token one line below the closing `};` is inside a 1-line
    // below-window anchored to the statement's last physical line - proving
    // the below-anchor is the end, not the start (a start-anchored window
    // would land inside the block and miss it).
    r.require_below = Some(win(1, "import-ok"));
    let src = "use tracing::{\n    warn,\n};\n// import-ok\n";
    assert!(run(r, src).is_empty());
}

#[test]
fn join_wrapped_use_sample_can_be_legitimately_excepted() {
    let mut r = rs(rule("use "));
    r.join_wrapped_use = true;
    r.except = vec![r"^use a::b;$".into()];
    assert_eq!(run(r, "use a::b;\nuse a::c;\n"), vec![(2, "r".into())]);
}

#[test]
fn join_wrapped_use_skip_after_exempts_past_boundary() {
    // The join pass must honour `skip_after`: the wrapped import above the
    // `#[cfg(test)]` boundary fires (line 1); the one inside the test module
    // is past the boundary and exempt. Before the fix the latch never armed
    // for a join rule, so both fired.
    let mut r = rs(rule("use tracing::.*warn"));
    r.join_wrapped_use = true;
    r.skip_after = Some("^#\\[cfg\\(test\\)\\]".into());
    let src = "\
use tracing::{
    warn,
};
#[cfg(test)]
mod tests {
    use tracing::{
        warn,
    };
}
";
    assert_eq!(run(r, src), vec![(1, "r".into())]);
}

#[test]
fn import_must_finish_at_or_before_the_cut() {
    let mut r = rs(rule("use .*forbidden"));
    r.join_wrapped_use = true;
    r.skip_after = Some("BOUNDARY".into());
    let source = "use a::{\n    // BOUNDARY\n    forbidden,\n};\n";
    assert_eq!(
        run_classed(r, "lib.rs", source, FileClass::default()),
        (vec![], false)
    );
}
