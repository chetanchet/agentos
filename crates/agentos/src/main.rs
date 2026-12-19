use std::env;
use std::path::Path;

fn main() {
    let args: Vec<String> = env::args().collect();
    let argv0 = args
        .first()
        .and_then(|s| Path::new(s).file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("agentos");
    let rest = if args.len() > 1 { &args[1..] } else { &[] };

    let code = match argv0 {
        "init" => agent_init::run_init(),
        "sh" | "ash" => agent_shell::run_shell(rest),
        "agent" => agent_runtime::run_agent(rest),
        "poweroff" => agent_common::sys::poweroff(),
        "reboot" => agent_common::sys::reboot(),
        "halt" => agent_common::sys::halt(),
        name if agent_shell::is_builtin(name) => agent_shell::run_builtin(name, rest),
        _ => {
            if std::process::id() == 1 {
                agent_init::run_init();
            }
            // If called as "agentos <subcmd>", dispatch explicitly.
            if let Some(sub) = rest.first() {
                match sub.as_str() {
                    "init" => agent_init::run_init(),
                    "sh" | "ash" => agent_shell::run_shell(&rest[1..]),
                    "agent" => agent_runtime::run_agent(&rest[1..]),
                    _ => agent_runtime::run_agent(rest),
                }
            } else {
                agent_shell::run_shell(&[])
            }
        }
    };

    std::process::exit(code);
}
