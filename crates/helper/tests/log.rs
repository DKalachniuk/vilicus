//! Keep this test in its own binary so other tests can't write to the process-wide logger.

use std::fs;
use vilicus_helper::log::{init, line};

#[test]
fn lines_are_appended_to_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("helper.log");
    init(path.clone(), false);
    line("first");
    line(format_args!("second {}\n\x1b[31m", 2));
    let text = fs::read_to_string(&path).unwrap();
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].ends_with(" first"));
    assert!(lines[1].ends_with(r" second 2\n\u{1b}[31m"));
}
