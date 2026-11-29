use std::process::ExitCode;

use app::cli::{
    CliMode, parse_args, print_usage, run_audit, run_audit_corpus, run_bench, run_bench_template,
    run_reftest, run_screenshot,
};
use app::window::run_window;

fn main() -> ExitCode {
    let mode = match parse_args(std::env::args()) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("error: {e}");
            print_usage();
            return ExitCode::from(2);
        }
    };

    let result = match mode {
        CliMode::Help => {
            print_usage();
            Ok(())
        }
        CliMode::Screenshot {
            url,
            out_path,
            width,
            height,
            full_page,
        } => run_screenshot(&url, &out_path, width, height, full_page),
        CliMode::Bench { url, width, height } => run_bench(&url, width, height),
        CliMode::Audit {
            url,
            out_path,
            json_path,
            width,
            height,
        } => run_audit(&url, out_path.as_ref(), json_path.as_ref(), width, height),
        CliMode::AuditCorpus {
            corpus_path,
            out_path,
            json_path,
            width,
            height,
        } => run_audit_corpus(
            &corpus_path,
            out_path.as_ref(),
            json_path.as_ref(),
            width,
            height,
        ),
        CliMode::BenchTemplate {
            urls,
            width,
            height,
        } => run_bench_template(&urls, width, height),
        CliMode::Reftest {
            dir,
            width,
            height,
            filter,
            save_diffs,
        } => run_reftest(&dir, width, height, filter.as_deref(), save_diffs.as_deref()),
        CliMode::Window {
            url,
            width,
            height,
            debug_prefetch,
            debug_template,
        } => run_window(url, width, height, debug_prefetch, debug_template),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
