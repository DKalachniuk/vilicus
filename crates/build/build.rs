//! Reads `VILICUS_BUILD` (a build id) and `VILICUS_PUBLISHED` (`1`) from the environment and
//! hands the stamp to the crate as `VILICUS_STAMP=<id>|<0|1>` (`|0` when there is no id).

use std::env;

/// `YYYYMMDDTHHMMSSZ-<7-40 lowercase hex>[-dirty]` (the same rule as `BuildId::parse`).
fn valid_id(id: &str) -> bool {
    let rest = id.strip_suffix("-dirty").unwrap_or(id);
    let Some((time, commit)) = rest.split_once('-') else {
        return false;
    };
    let b = time.as_bytes();
    b.len() == 16
        && b[8] == b'T'
        && b[15] == b'Z'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 8 || i == 15 || c.is_ascii_digit())
        && (7..=40).contains(&commit.len())
        && commit
            .bytes()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn main() {
    println!("cargo:rerun-if-env-changed=VILICUS_BUILD");
    println!("cargo:rerun-if-env-changed=VILICUS_PUBLISHED");
    println!("cargo:rerun-if-changed=build.rs");
    let id = env::var("VILICUS_BUILD").unwrap_or_default();
    let published = env::var("VILICUS_PUBLISHED").is_ok_and(|v| v == "1");
    if !id.is_empty() && !valid_id(&id) {
        panic!(
            "VILICUS_BUILD={id:?} is not a build id (expected YYYYMMDDTHHMMSSZ-<commit>[-dirty], commit 7-40 lowercase hex)"
        );
    }
    if published && id.is_empty() {
        panic!("VILICUS_PUBLISHED=1 needs VILICUS_BUILD (a published build must have a build id)");
    }
    println!(
        "cargo:rustc-env=VILICUS_STAMP={id}|{}",
        if id.is_empty() {
            '0'
        } else if published {
            '1'
        } else {
            '0'
        }
    );
}
