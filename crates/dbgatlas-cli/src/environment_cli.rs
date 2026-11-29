use super::*;
use clap::Args;

#[derive(Args)]
pub(super) struct Target {
    #[arg(long)]
    environment_id: String,
    #[arg(long)]
    project_root: PathBuf,
    /// Wait for an update without changing the operation deadline.
    #[arg(long, value_parser = clap::value_parser!(u64).range(0..=30000))]
    wait_ms: Option<u64>,
    #[arg(long)]
    endpoint: Option<SocketAddr>,
}

#[derive(Subcommand)]
pub(super) enum EnvironmentCommand {
    List {
        #[arg(long)]
        search: Option<String>,
        #[arg(long)]
        group: Option<String>,
        #[arg(long = "tag")]
        tags: Vec<String>,
        #[arg(long)]
        online: bool,
        #[arg(long)]
        endpoint: Option<SocketAddr>,
    },
    Exec {
        #[command(flatten)]
        target: Target,
        #[arg(long, default_value = "powershell", value_parser = ["powershell", "cmd"])]
        shell: String,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        timeout_ms: Option<u64>,
        #[arg(allow_hyphen_values = true)]
        command: String,
    },
    /// Run a command across a fixed selection of environments.
    ExecMany {
        #[arg(long)]
        project_root: PathBuf,
        #[arg(long = "environment-id")]
        environment_ids: Vec<String>,
        #[arg(long = "alias")]
        aliases: Vec<String>,
        #[arg(long)]
        group: Option<String>,
        #[arg(long = "tag")]
        tags: Vec<String>,
        #[arg(long)]
        max_parallel: Option<usize>,
        #[arg(long, default_value = "powershell", value_parser = ["powershell", "cmd"])]
        shell: String,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        timeout_ms: Option<u64>,
        #[arg(long)]
        wait_ms: Option<u64>,
        #[arg(long)]
        endpoint: Option<SocketAddr>,
        #[arg(allow_hyphen_values = true)]
        command: String,
    },
    /// Manage controller loopback TCP forwarders.
    Tunnel {
        #[command(subcommand)]
        command: TunnelCommand,
    },
    Upload {
        #[command(flatten)]
        target: Target,
        local_path: PathBuf,
        remote_path: String,
    },
    Download {
        #[command(flatten)]
        target: Target,
        remote_path: String,
        #[arg(
            required_unless_present = "as_artifact",
            conflicts_with = "as_artifact"
        )]
        local_path: Option<PathBuf>,
        #[arg(long)]
        as_artifact: bool,
    },
}

#[derive(Subcommand)]
pub(super) enum TunnelCommand {
    Start {
        #[arg(long)]
        environment_id: String,
        remote_address: SocketAddr,
        #[arg(long)]
        local_port: Option<u16>,
        #[arg(long)]
        endpoint: Option<SocketAddr>,
    },
    List {
        #[arg(long)]
        environment_id: Option<String>,
        #[arg(long)]
        endpoint: Option<SocketAddr>,
    },
    Stop {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        tunnel_id: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        endpoint: Option<SocketAddr>,
    },
}

pub(super) fn run(command: EnvironmentCommand, as_json: bool) -> Result<()> {
    let (target, method, mut params) = match command {
        EnvironmentCommand::List {
            search,
            group,
            tags,
            online,
            endpoint,
        } => {
            let params = json!({"search": search, "group": group, "tags": tags, "online": online.then_some(true)});
            return print_rpc_response(
                call_service(endpoint, "environment.list", params)?,
                as_json,
            );
        }
        EnvironmentCommand::Exec {
            target,
            shell,
            cwd,
            timeout_ms,
            command,
        } => (
            target,
            "environment.exec",
            json!({"command": command, "shell": shell, "cwd": cwd, "timeout_ms": timeout_ms}),
        ),
        EnvironmentCommand::ExecMany {
            project_root,
            environment_ids,
            aliases,
            group,
            tags,
            max_parallel,
            shell,
            cwd,
            timeout_ms,
            wait_ms,
            endpoint,
            command,
        } => {
            let params = json!({"project_root":std::path::absolute(project_root)?,"environment_ids":environment_ids,"aliases":aliases,"group":group,"tags":tags,"max_parallel":max_parallel,"shell":shell,"cwd":cwd,"timeout_ms":timeout_ms,"wait_ms":wait_ms,"command":command});
            return print_rpc_response(
                call_service(endpoint, "environment.exec_many", params)?,
                as_json,
            );
        }
        EnvironmentCommand::Tunnel { command } => {
            let (endpoint, method, params) = match command {
                TunnelCommand::Start {
                    environment_id,
                    remote_address,
                    local_port,
                    endpoint,
                } => (
                    endpoint,
                    "environment.tunnel.start",
                    json!({"environment_id":environment_id,"remote_address":remote_address,"local_port":local_port}),
                ),
                TunnelCommand::List {
                    environment_id,
                    endpoint,
                } => (
                    endpoint,
                    "environment.tunnel.list",
                    json!({"environment_id":environment_id}),
                ),
                TunnelCommand::Stop {
                    tunnel_id,
                    all,
                    endpoint,
                } => (
                    endpoint,
                    "environment.tunnel.stop",
                    json!({"tunnel_id":tunnel_id,"all":all}),
                ),
            };
            return print_rpc_response(call_service(endpoint, method, params)?, as_json);
        }
        EnvironmentCommand::Upload {
            target,
            local_path,
            remote_path,
        } => (
            target,
            "environment.upload",
            json!({"local_path": std::path::absolute(local_path)?, "remote_path": remote_path}),
        ),
        EnvironmentCommand::Download {
            target,
            remote_path,
            local_path,
            as_artifact,
        } => {
            let local_path = local_path.map(std::path::absolute).transpose()?;
            (
                target,
                "environment.download",
                json!({"local_path": local_path, "remote_path": remote_path, "as_artifact": as_artifact}),
            )
        }
    };
    params["project_root"] = json!(std::path::absolute(target.project_root)?);
    params["environment_id"] = json!(target.environment_id);
    params["wait_ms"] = json!(target.wait_ms);
    print_rpc_response(call_service(target.endpoint, method, params)?, as_json)
}
