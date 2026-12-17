//
// main.rs
//
// Copyright (C) 2022-2025 Posit Software, PBC. All rights reserved.
// Modifications copyright (C) 2026 Jonathan Marc Bearak
//

// The library crate (`src/lib.rs`) owns the entire module tree. This binary is
// a thin shim over it: it parses argv and dispatches into `raven::cli` /
// `raven::backend`, linking the already-compiled library rather than
// recompiling every module a second time as a separate bin-crate module tree.
// Re-declaring modules here (`mod foo;`) would resurrect that second tree — a
// full duplicate compile AND a duplicated unit-test run. Declare new top-level
// modules in `lib.rs`, never here.
use raven::workspace_trust::WorkspaceTrust;
use raven::{backend, cli};
use std::env;

fn print_usage() {
    println!(
        "raven {}, a static analyzer and language server for R.",
        env!("CARGO_PKG_VERSION")
    );
    print!(
        r#"
Usage: raven [OPTIONS]
       raven console [OPTIONS] [R OPTIONS...]
       raven check [PATHS...] [--workspace DIR]
       raven graph [--workspace DIR] [--format text|json]
       raven parse [FILES...] [--workspace DIR] [--format json]
       raven lint [PATHS...]
       raven analysis-stats <path> [--csv] [--only <phase>]
       raven packages <fetch|freeze|update|build-shipped-db|build-embedded-base|validate-shipped-db> [OPTIONS]
       raven freeze [ARGS]          (alias for: raven packages freeze)
       raven fetch  [ARGS]          (alias for: raven packages fetch)

Available options:

--untrusted                  Restrict workspace code execution, including with --stdio
                             (also RAVEN_UNTRUSTED=1, true, or yes, case-insensitive)
                             An LSP client cannot override this restriction
--stdio                      Start the LSP server using stdio transport
--version                    Print the version
--help                       Print this help message

Subcommands:

check [PATHS...]             Index the workspace and report full diagnostics
                             (syntax, semantic, cross-file, package, lints)
  --workspace DIR            Workspace root to index (default: current directory)
graph                        Print the cross-file graph Raven builds for the
                             workspace (--format json is the stable contract)
parse [FILES...]             Print each R file's statements, comments, and
                             syntax tree as JSON, one document per line
lint [PATHS...]              Run the native style linter on files / directories
analysis-stats <path>        Profile workspace analysis phases
  --csv                      Output results in CSV format
  --only <phase>             Run only the specified phase
                             (scan, parse, metadata, scope, packages)
packages <subcommand>        Generate / maintain package databases
  freeze                     Write symbols exported by packages used in this repo to .raven/packages.json
  fetch                      Like freeze, but fetches package exports from r-universe (use when packages aren't installed locally)
  update                     Download Raven's package symbol database (for use in CI when packages aren't installed in the runner)
  build-shipped-db           Maintainer-only package symbol database builder
  build-embedded-base        Maintainer-only embedded base-package table builder
  validate-shipped-db       Maintainer-only names.db compatibility/integrity validator
freeze, fetch                Top-level aliases for raven packages freeze/fetch

"#
    );
    println!("Run `raven <command> --help` for command-specific help.");
    println!("Docs: {}", env!("CARGO_PKG_REPOSITORY"));
}

fn trust_from_env() -> WorkspaceTrust {
    let Some(value) = env::var_os("RAVEN_UNTRUSTED") else {
        return WorkspaceTrust::Trusted;
    };
    match value.to_ascii_lowercase().to_str() {
        Some("1" | "true" | "yes") => WorkspaceTrust::Restricted,
        Some("0" | "false" | "no" | "") => WorkspaceTrust::Trusted,
        _ => {
            eprintln!(
                "raven: warning: unknown RAVEN_UNTRUSTED value {value:?}, using restricted mode"
            );
            WorkspaceTrust::Restricted
        }
    }
}

/// Print a subcommand's error the way Rust's `main` would (`Error: ...`, exit
/// code 1), but escaped: see `cli::shared::render_cli_error`.
fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{}", cli::shared::render_cli_error(&err));
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> anyhow::Result<()> {
    let mut trust = trust_from_env();
    // Accept the global flag on either side of a subcommand. The console
    // passes everything after --args verbatim to the user's R program.
    let mut args: Vec<_> = env::args_os().skip(1).collect();
    let mut passthrough = false;
    args.retain(|arg| {
        passthrough |= arg == "--args";
        if passthrough {
            return true;
        }
        if arg.as_encoded_bytes().starts_with(b"--untrusted=") {
            eprintln!("raven: --untrusted takes no value");
            std::process::exit(2);
        }
        if arg == "--untrusted" {
            trust = WorkspaceTrust::Restricted;
            return false;
        }
        true
    });

    // `raven console` embeds R, which must own the process's main thread, so
    // it is dispatched before any tokio runtime (and its threads) exists.
    if args.first().is_some_and(|a| a == "console") {
        #[cfg(any(unix, windows))]
        std::process::exit(raven::console::main(
            args.into_iter().skip(1).collect(),
            trust,
        ));
        #[cfg(not(any(unix, windows)))]
        {
            eprintln!("raven console is not available on this platform yet; use R instead.");
            std::process::exit(2);
        }
    }
    let args = args
        .into_iter()
        .map(|arg| {
            arg.into_string()
                .map_err(|_| anyhow::anyhow!("invalid UTF-8 argument"))
        })
        .collect::<anyhow::Result<_>>()?;
    // Everything below can walk an R syntax tree, so it runs on threads with
    // the analysis stack: see `raven::analysis_stack` (issue #882).
    raven::analysis_stack::run_main(move || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_stack_size(raven::analysis_stack::stack_size())
            .build()?
            .block_on(async_main(args, trust))
    })?
}

async fn async_main(args: Vec<String>, trust: WorkspaceTrust) -> anyhow::Result<()> {
    let mut use_stdio = false;

    match args.first().map(String::as_str) {
        Some("help") => {
            print_usage();
            return Ok(());
        }
        Some("analysis-stats") => {
            cli::shared::init_cli_logger();
            let mut rest = args.into_iter().skip(1);
            match cli::analysis_stats::parse_args(&mut rest) {
                Ok(stats_args) => {
                    let results = cli::analysis_stats::run_analysis_stats(&stats_args);
                    if stats_args.csv {
                        cli::analysis_stats::print_results_csv(&results);
                    } else {
                        cli::analysis_stats::print_results(&results);
                    }
                    return Ok(());
                }
                Err(e) if e == "HELP" => {
                    cli::analysis_stats::print_help();
                    return Ok(());
                }
                Err(e) => {
                    return Err(anyhow::anyhow!("analysis-stats: {}", e));
                }
            }
        }
        Some("lint") => {
            cli::shared::init_cli_logger();
            let rest = args.into_iter().skip(1);
            match cli::lint::parse_args(rest) {
                Ok(lint_args) => {
                    let code = cli::lint::run(lint_args, trust);
                    std::process::exit(code);
                }
                Err(msg) if msg == "HELP" => {
                    cli::lint::print_help();
                    return Ok(());
                }
                Err(msg) => {
                    return Err(anyhow::anyhow!("raven lint: {}", msg));
                }
            }
        }
        Some("check") => {
            cli::shared::init_cli_logger();
            let rest = args.into_iter().skip(1);
            match cli::check::parse_args(rest) {
                Ok(check_args) => {
                    // `main` is already `#[tokio::main]`, so await directly —
                    // no nested runtime.
                    let code = cli::check::run(check_args, trust).await;
                    std::process::exit(code);
                }
                Err(msg) if msg == "HELP" => {
                    cli::check::print_help();
                    return Ok(());
                }
                Err(msg) => {
                    return Err(anyhow::anyhow!("raven check: {}", msg));
                }
            }
        }
        Some("graph") => {
            cli::shared::init_cli_logger();
            let rest = args.into_iter().skip(1);
            match cli::graph::parse_args(rest) {
                Ok(graph_args) => {
                    let code = cli::graph::run(graph_args, trust).await;
                    std::process::exit(code);
                }
                Err(msg) if msg == "HELP" => {
                    cli::graph::print_help();
                    return Ok(());
                }
                Err(msg) => {
                    return Err(anyhow::anyhow!("raven graph: {}", msg));
                }
            }
        }
        Some("parse") => {
            cli::shared::init_cli_logger();
            let rest = args.into_iter().skip(1);
            match cli::parse::parse_args(rest) {
                Ok(parse_args) => {
                    let code = cli::parse::run(parse_args, trust).await;
                    std::process::exit(code);
                }
                Err(msg) if msg == "HELP" => {
                    cli::parse::print_help();
                    return Ok(());
                }
                Err(msg) => {
                    return Err(anyhow::anyhow!("raven parse: {}", msg));
                }
            }
        }
        Some("packages") => {
            cli::shared::init_cli_logger();
            let rest = args.into_iter().skip(1);
            match cli::packages::run(rest, trust).await {
                Ok(()) => return Ok(()),
                Err(msg) if msg == "HELP" => {
                    cli::packages::print_help();
                    return Ok(());
                }
                Err(msg) => {
                    return Err(anyhow::anyhow!("raven packages: {}", msg));
                }
            }
        }
        Some(tok) if cli::packages_top_level_alias(tok).is_some() => {
            cli::shared::init_cli_logger();
            let alias = args[0].clone();
            let rest = args.into_iter();
            match cli::packages::run(rest, trust).await {
                Ok(()) => return Ok(()),
                Err(msg) if msg == "HELP" => {
                    cli::packages::print_help();
                    return Ok(());
                }
                Err(msg) => {
                    return Err(anyhow::anyhow!("raven {}: {}", alias, msg));
                }
            }
        }
        _ => {}
    }

    for arg in &args {
        match arg.as_str() {
            "--stdio" => use_stdio = true,
            "--version" => {
                println!("raven {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--help" => {
                print_usage();
                return Ok(());
            }
            other => {
                return Err(anyhow::anyhow!("Unknown argument: '{other}'"));
            }
        }
    }

    if !use_stdio {
        print_usage();
        return Ok(());
    }

    env_logger::init();

    backend::start_lsp(trust).await
}
