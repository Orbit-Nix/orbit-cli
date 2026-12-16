// OrbitOS — Unified system rebuilder, sync, package runner, and secret management CLI

mod flakes;
mod appimages;
mod animation;
mod chats;
mod cli;
mod deb;
mod distro;
mod fetch;
mod install;
pub mod installer;
mod proto;
mod rebuild;
mod run;
mod secrets;
mod shell;
mod ssh;
mod sync;
mod update;
mod util;

use clap::Parser;
use cli::{Commands, OrbitCli};
use distro::ensure_nixos;
use rebuild::{execute_rebuild, RebuildOptions};
use util::print_err;

fn main() {
    if let Err(e) = real_main() {
        print_err(&format!("{:#}", e));
        std::process::exit(1);
    }
}

fn real_main() -> anyhow::Result<()> {
    // --- DISTRO COMPATIBILITY CHECK ---
    if let Err(e) = ensure_nixos() {
        print_err(&format!("{}", e));
        std::process::exit(1);
    }

    let args: Vec<String> = std::env::args().collect();

    // Animations / Easter eggs when ran with no argument
    if args.len() <= 1 {
        return animation::play_animation(animation::AnimationType::Orbit);
    }

    // Case 2: Early easter egg interception and legacy rebuild argument support
    if args.len() > 1 {
        let first_arg = args[1].as_str();

        match first_arg {
            "fetch" | "orbitfetch" => {
                let keep_looping = args.iter().any(|a| a == "-l" || a == "--loop");
                return fetch::run_fetch(keep_looping);
            }
            "love" | "luv" | "<3" | "heart" => {
                return animation::play_animation(animation::AnimationType::Heart);
            }
            "mini-love" | "mini-luv" | "mini-heart" | "minilove" | "miniluv" | "miniheart" => {
                return animation::play_animation(animation::AnimationType::MiniHeart);
            }
            "mini" | "mini-orbit" | "miniorbit" => {
                if let Some(second_arg) = args.get(2).map(|s| s.as_str()) {
                    match second_arg {
                        "love" | "luv" | "<3" | "heart" => {
                            return animation::play_animation(animation::AnimationType::MiniHeart);
                        }
                        _ => {
                            return animation::play_animation(animation::AnimationType::Orbit);
                        }
                    }
                }
                return animation::play_animation(animation::AnimationType::Orbit);
            }
            "orbit" => {
                if let Some(second_arg) = args.get(2).map(|s| s.as_str()) {
                    match second_arg {
                        "love" | "luv" | "<3" | "heart" => {
                            return animation::play_animation(animation::AnimationType::Heart);
                        }
                        _ => {}
                    }
                } else if args.len() == 2 {
                    return animation::play_animation(animation::AnimationType::Orbit);
                }
            }
            "shell" => {
                let shell_arg = args.get(2).cloned();
                return shell::handle_shell_command(shell_arg);
            }
            _ => {}
        }

        let known_actions = ["switch", "test", "boot", "build", "build-only", "dry", "clean"];
        if known_actions.contains(&first_arg) {
            let opts = cli::parse_flexible_rebuild_args(&args[1..], None);
            return execute_rebuild(opts);
        }
    }

    // --- CLI COMMAND DISPATCH ---
    let cli = OrbitCli::parse();

    match cli.command {
        Some(Commands::Rebuild(r_args)) => {
            let mut opts = RebuildOptions {
                action: rebuild::RebuildAction::Switch,
                host: r_args.host,
                flake_dir: cli.flake,
                update: r_args.update,
                dry: r_args.dry,
                ask: r_args.ask,
                show_trace: r_args.show_trace,
                extra_args: r_args.extra_args,
                no_chat_sync: r_args.no_chat_sync,
                no_ssh_prompt: r_args.no_ssh_prompt,
                no_hypr_reload: r_args.no_hypr_reload,
            };

            if r_args.test {
                opts.action = rebuild::RebuildAction::Test;
            } else if r_args.vm {
                opts.action = rebuild::RebuildAction::Vm;
            } else if r_args.dry {
                opts.action = rebuild::RebuildAction::Dry;
            }

            execute_rebuild(opts)?;
        }
        Some(Commands::Shell { shell }) => {
            shell::handle_shell_command(shell)?;
        }
        Some(Commands::Run { query, sources }) => {
            run::handle_run(&query, true, &sources)?;
        }
        Some(Commands::Env { query, sources }) => {
            run::handle_run(&query, false, &sources)?;
        }
        Some(Commands::Update) => {
            update::update_flake(cli.flake.as_deref())?;
        }
        Some(Commands::Build(common)) => {
            let opts = RebuildOptions {
                action: rebuild::RebuildAction::Build,
                host: common.host,
                flake_dir: cli.flake,
                update: common.update,
                dry: common.dry,
                ask: common.ask,
                show_trace: common.show_trace,
                extra_args: common.extra_args,
                no_chat_sync: common.no_chat_sync,
                no_ssh_prompt: common.no_ssh_prompt,
                no_hypr_reload: common.no_hypr_reload,
            };
            execute_rebuild(opts)?;
        }
        Some(Commands::Test(common)) => {
            let opts = RebuildOptions {
                action: rebuild::RebuildAction::Test,
                host: common.host,
                flake_dir: cli.flake,
                update: common.update,
                dry: common.dry,
                ask: common.ask,
                show_trace: common.show_trace,
                extra_args: common.extra_args,
                no_chat_sync: common.no_chat_sync,
                no_ssh_prompt: common.no_ssh_prompt,
                no_hypr_reload: common.no_hypr_reload,
            };
            execute_rebuild(opts)?;
        }
        Some(Commands::BuildOnly(common)) => {
            let opts = RebuildOptions {
                action: rebuild::RebuildAction::Build,
                host: common.host,
                flake_dir: cli.flake,
                update: common.update,
                dry: common.dry,
                ask: common.ask,
                show_trace: common.show_trace,
                extra_args: common.extra_args,
                no_chat_sync: common.no_chat_sync,
                no_ssh_prompt: common.no_ssh_prompt,
                no_hypr_reload: common.no_hypr_reload,
            };
            execute_rebuild(opts)?;
        }
        Some(Commands::Dry(common)) => {
            let opts = RebuildOptions {
                action: rebuild::RebuildAction::Dry,
                host: common.host,
                flake_dir: cli.flake,
                update: common.update,
                dry: true,
                ask: common.ask,
                show_trace: common.show_trace,
                extra_args: common.extra_args,
                no_chat_sync: common.no_chat_sync,
                no_ssh_prompt: common.no_ssh_prompt,
                no_hypr_reload: common.no_hypr_reload,
            };
            execute_rebuild(opts)?;
        }
        Some(Commands::Clean { dry, ask, extra_args }) => {
            let opts = RebuildOptions {
                action: rebuild::RebuildAction::Clean,
                host: None,
                flake_dir: cli.flake,
                update: false,
                dry,
                ask,
                show_trace: false,
                extra_args,
                no_chat_sync: true,
                no_ssh_prompt: true,
                no_hypr_reload: true,
            };
            execute_rebuild(opts)?;
        }
        Some(Commands::Sync) => {
            sync::sync_config(cli.flake.as_deref())?;
        }
        Some(Commands::Secrets { cmd }) => {
            secrets::handle_secrets_command(cmd, cli.flake.as_deref())?;
        }
        Some(Commands::Install { config }) => {
            install::install_orbit(config.as_deref())?;
        }
        Some(Commands::Fetch { keep_looping }) => {
            fetch::run_fetch(keep_looping)?;
        }
        Some(Commands::Orbit) => {
            animation::play_animation(animation::AnimationType::Orbit)?;
        }
        Some(Commands::Love) => {
            animation::play_animation(animation::AnimationType::Heart)?;
        }
        Some(Commands::Mini { variant }) => {
            match variant.as_deref() {
                Some("love") | Some("luv") | Some("<3") | Some("heart") => {
                    animation::play_animation(animation::AnimationType::MiniHeart)?;
                }
                _ => {
                    animation::play_animation(animation::AnimationType::Orbit)?;
                }
            }
        }
        None => {
            animation::play_animation(animation::AnimationType::Orbit)?;
        }
    }

    Ok(())
}
