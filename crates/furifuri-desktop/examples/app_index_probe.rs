//! Strictly read-only local application index probe.
//!
//! Scans the local machine's desktop application index without launching any
//! application, prints the total count of indexed applications, and resolves
//! any CLI query arguments deterministically.
//!
//! Usage:
//!   cargo run -p furifuri-desktop --example app_index_probe -- Finder Safari "VS Code"

use furifuri_desktop::{AppResolution, default_desktop_executor, resolve_app_query};

fn main() {
    let executor = default_desktop_executor();
    let apps = match executor.list_indexed_apps() {
        Ok(apps) => apps,
        Err(err) => {
            eprintln!("error: failed to scan local application index: {err}");
            std::process::exit(1);
        }
    };

    println!("Indexed desktop applications: {}", apps.len());
    for sample in apps.iter().take(5) {
        println!(
            "  sample: {} ({}) -> {}",
            sample.display_name,
            if sample.bundle_id.is_empty() {
                "<no-bundle-id>"
            } else {
                sample.bundle_id.as_str()
            },
            sample.app_path.display()
        );
    }

    let queries: Vec<String> = std::env::args().skip(1).collect();
    if queries.is_empty() {
        println!("No query arguments provided. Example: -- Finder");
        return;
    }

    for query in queries {
        match resolve_app_query(&apps, &query) {
            AppResolution::Matched(entry) => {
                println!(
                    "Query `{query}` => MATCHED: {} ({}) [{}]",
                    entry.display_name,
                    entry.bundle_id,
                    entry.app_path.display()
                );
            }
            AppResolution::Ambiguous(candidates) => {
                println!(
                    "Query `{query}` => AMBIGUOUS ({} candidates):",
                    candidates.len()
                );
                for cand in candidates {
                    println!("  - {} ({})", cand.display_name, cand.bundle_id);
                }
            }
            AppResolution::NotFound => {
                println!("Query `{query}` => NOT_FOUND");
            }
        }
    }
}
