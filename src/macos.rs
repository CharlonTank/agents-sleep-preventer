use crate::hook_config::*;

mod authorization;
mod claude_profiles;
use claude_profiles::claude_config_dirs;
mod auto_resume;
mod dictation;
mod logging;
mod native_dialogs;
mod notifications;
mod objc_utils;
mod popover;
mod runtime_dir;
mod monitor;
mod settings;
mod telegram;
mod update;
mod workshop;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use core_foundation::array::CFArray;
use core_foundation::base::{kCFAllocatorDefault, CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::runloop::{
    kCFRunLoopDefaultMode, CFRunLoopAddSource, CFRunLoopGetCurrent, CFRunLoopRun,
};
use core_foundation::string::CFString;
use dictation::{run_onboarding_if_needed, DictationManager};
use global_hotkey::{
    hotkey::{Code, HotKey, Modifiers},
    GlobalHotKeyEvent, GlobalHotKeyManager,
};
use io_kit_sys::types::*;
use io_kit_sys::*;
use mach2::port::MACH_PORT_NULL;
use objc::{class, msg_send, sel, sel_impl};
use serde::Serialize;
use serde_json::json;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use sysinfo::System;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOPMGetThermalWarningLevel(level: *mut u32) -> i32;
    fn IOPMCopyCPUPowerStatus(status: *mut CFDictionaryRef) -> i32;
    fn IOPMCopyAssertionsStatus(status: *mut CFDictionaryRef) -> i32;
}
use tao::event::{Event, StartCause};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem},
    MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
};

static LID_JUST_CLOSED: AtomicBool = AtomicBool::new(false);
static LID_WAS_CLOSED: AtomicBool = AtomicBool::new(false);
static CURRENT_PID_INDEX: AtomicUsize = AtomicUsize::new(0);
static CURRENT_INACTIVE_INDEX: AtomicUsize = AtomicUsize::new(0);
static MANUAL_SLEEP_PREVENTION: AtomicBool = AtomicBool::new(true);

/// Give Claude Code time to update its session registry after firing a hook.
const ATTENTION_RECONCILE_GRACE_SECS: u64 = 10;
/// Fallback for agents without an authoritative session status.
const ATTENTION_FALLBACK_EXPIRY_SECS: u64 = 6 * 60 * 60;
const IDLE_TIMEOUT_SECS: u64 = 30;
const IDLE_CPU_THRESHOLD: f32 = 0.5;
/// %CPU above which a descendant of an agent process (build, test run,
/// spawned tool) counts as still-working for staleness decisions. Higher
/// than IDLE_CPU_THRESHOLD so idle MCP-server children don't pin the marker.
const DESCENDANT_BUSY_CPU: f32 = 5.0;
/// Hard cap on tree-busy retention: a marker whose mtime no hook event has
/// refreshed for this long is removed even if a descendant still burns CPU
/// (idle-but-hot Chromium/MCP helpers, leftover dev servers). Genuinely
/// working agents keep refreshing the marker via the hook events.
const TREE_BUSY_MAX_AGE_SECS: u64 = 30 * 60;
const APP_BUNDLE_PATH: &str = "/Applications/AgentsSleepPreventer.app";
const APP_BINARY_PATH: &str = "/Applications/AgentsSleepPreventer.app/Contents/MacOS/asp";
const OWNED_HOOK_MARKERS: [&str; 4] = [
    "AgentsSleepPreventer.app/Contents/MacOS/asp",
    "/usr/local/bin/asp",
    "/usr/local/bin/agents-sleep-preventer",
    "claude-sleep-preventer",
];
/// Substrings identifying ASP-owned hook entries in a Claude profile's
/// settings.json. Every profile points at the scripts in ~/.claude/hooks.
const CLAUDE_HOOK_MARKERS: [&str; 5] = [
    ".claude/hooks/prevent-sleep.sh",
    ".claude/hooks/refresh-sleep.sh",
    ".claude/hooks/allow-sleep.sh",
    ".claude/hooks/agent-attention.sh",
    ".claude/hooks/agent-interrupted.sh",
];
/// Claude Code events that refresh the working marker without resetting the
/// turn state (`asp refresh`). SubagentStart and SubagentStop fire in the
/// main session while (background) subagents run, so multi-agent
/// orchestration keeps refreshing the marker after the turn-level Stop hook
/// has already fired — without clearing its deferred-notification flag.
/// Only UserPromptSubmit runs `asp start` (a new turn resets the task clock).
const CLAUDE_REFRESH_EVENTS: [&str; 5] = [
    "PreToolUse",
    "PostToolUse",
    "PreCompact",
    "SubagentStart",
    "SubagentStop",
];

#[derive(Parser)]
#[command(name = "asp")]
#[command(about = "Keep your Mac awake while coding agents are working")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Register current agent process and disable sleep
    Start {
        /// Explicit agent PID for managed heartbeat hooks
        #[arg(long, hide = true)]
        pid: Option<u32>,
    },
    /// Unregister current agent process and re-enable sleep if no others
    Stop {
        /// Explicit agent PID for managed heartbeat hooks
        #[arg(long, hide = true)]
        pid: Option<u32>,
    },
    /// Refresh the working marker without resetting turn state (hook)
    #[command(hide = true)]
    Refresh {
        /// Explicit agent PID for managed heartbeat hooks
        #[arg(long, hide = true)]
        pid: Option<u32>,
    },
    /// Show current status
    Status,
    /// List active/inactive instances as JSON
    List,
    /// Your sessions by project, with their names, profiles and accounts
    Sessions,
    /// Focus an agent instance by PID
    Focus { pid: u32 },
    /// Stop the Bash tasks (background or running) started by these agents
    StopTasks { pids: Vec<u32> },
    /// Clean up stale PIDs (interrupted sessions)
    Cleanup,
    /// Run as daemon with cleanup + thermal monitoring
    Daemon {
        #[arg(short, long, default_value = "1")]
        interval: u64,
    },
    /// Agent needs attention (hook): reads the hook JSON on stdin
    #[command(hide = true)]
    Attention,
    /// Agent's turn ended on an API error (StopFailure hook): reads the hook
    /// JSON on stdin and schedules an automatic resume
    #[command(hide = true)]
    Interrupted,
    /// Type "continue" into agents cut off by a network drop: on | off
    /// (prints the current setting when omitted)
    AutoResume { state: Option<String> },
    /// Show ASP in the menu bar: on | off (prints the current setting when
    /// omitted). Hidden, open the app again to reach its menu
    MenuIcon { state: Option<String> },
    /// Install the latest version and restart the app, without a window
    Update {
        /// Only print the installed and available versions, as JSON
        #[arg(long)]
        check: bool,
    },
    /// Run background agent (dictation + permissions, no UI)
    Agent,
    /// Run native menu bar app
    Menubar,
    /// Override sleep behavior: awake | sleep | when-done | auto
    Force {
        /// awake (always prevent sleep) | sleep (never prevent) | when-done
        /// (prevent while agents work, then sleep once) | auto
        /// (prints the current mode when omitted)
        mode: Option<String>,
        /// With when-done: sleep after this long even if agents still work
        /// (any duration: 45m, 1h30, 17h, "20 hours"), counted from now
        #[arg(long, value_name = "DURATION")]
        within: Option<String>,
    },
    /// Put the Mac to sleep every night: once past this time, the first time
    /// nobody is using it, agents working or not
    Bedtime {
        /// Local time (23:30, 2h, 1am) | off (prints the current setting
        /// when omitted)
        time: Option<String>,
    },
    /// Sleep on battery at or below this charge, agents working or not
    LowBattery {
        /// Percentage (10, 15%) | off (prints the current setting when
        /// omitted)
        percent: Option<String>,
    },
    /// Force reset: clear all PIDs and re-enable sleep
    Reset,
    /// Check thermal state
    Thermal,
    /// Install hooks and configure supported coding agents
    Install {
        /// Skip confirmation prompt
        #[arg(short, long)]
        yes: bool,
    },
    /// Uninstall hooks and restore defaults
    Uninstall {
        /// Keep Whisper model data (~1.5 GB)
        #[arg(short = 'k', long)]
        keep_model: bool,
        /// Keep coding agent hooks
        #[arg(long)]
        keep_hooks: bool,
        /// Keep app data and logs
        #[arg(long)]
        keep_data: bool,
    },
    /// Open the settings window
    Settings,
    /// Debug: list process names
    Debug,
    /// Open your named Claude Code sessions in iTerm ([workshop] in config.toml)
    Workshop {
        /// Claude Code profile ([workshop.profiles]); default: the last used
        profile: Option<String>,
        /// Even if Claude already runs in those folders
        #[arg(long)]
        force: bool,
        /// Only the tab holding this session, in a new tab
        #[arg(long)]
        only: Option<String>,
    },
    #[command(hide = true)]
    WorkshopPilot { plan: String },
    /// Watch RAM and disk, and name the Claude Code sessions behind a drift
    Monitor {
        #[command(subcommand)]
        command: monitor::MonitorCommand,
    },
    /// Talk with your coding agent sessions from Telegram, through your own bot
    Telegram {
        #[command(subcommand)]
        command: telegram::TelegramCommand,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if !matches!(cli.command, None | Some(Commands::Agent) | Some(Commands::Menubar)) {
        // A command piped into `head` ends quietly, like any Unix tool,
        // instead of panicking on the closed pipe. The long-lived app
        // processes keep ignoring it.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }

    match cli.command.unwrap_or(Commands::Menubar) {
        Commands::Start { pid } => cmd_start(pid)?,
        Commands::Stop { pid } => cmd_stop(pid)?,
        Commands::Refresh { pid } => cmd_refresh(pid)?,
        Commands::Status => cmd_status()?,
        Commands::List => cmd_list()?,
        Commands::Sessions => cmd_sessions(),
        Commands::Focus { pid } => cmd_focus(pid)?,
        Commands::StopTasks { pids } => cmd_stop_tasks(&pids)?,
        Commands::Cleanup => cmd_cleanup()?,
        Commands::Daemon { interval } => cmd_daemon(interval)?,
        Commands::Attention => cmd_attention()?,
        Commands::Interrupted => cmd_interrupted()?,
        Commands::AutoResume { state } => cmd_auto_resume(state)?,
        Commands::MenuIcon { state } => cmd_menu_icon(state)?,
        Commands::Update { check } => update::cmd_update(check)?,
        Commands::Agent => cmd_agent()?,
        Commands::Menubar => cmd_menubar()?,
        Commands::Force { mode, within } => cmd_force(mode, within)?,
        Commands::Bedtime { time } => cmd_bedtime(time)?,
        Commands::LowBattery { percent } => cmd_low_battery(percent)?,
        Commands::Reset => cmd_reset()?,
        Commands::Thermal => cmd_thermal()?,
        Commands::Install { yes } => cmd_install(yes)?,
        Commands::Uninstall {
            keep_model,
            keep_hooks,
            keep_data,
        } => cmd_uninstall(keep_model, keep_hooks, keep_data)?,
        Commands::Settings => cmd_settings()?,
        Commands::Debug => cmd_debug()?,
        Commands::Workshop { profile, force, only } => {
            std::process::exit(workshop::open(profile.as_deref(), force, only.as_deref())?)
        }
        Commands::WorkshopPilot { plan } => workshop::pilot(serde_json::from_str(&plan)?),
        Commands::Monitor { command } => std::process::exit(monitor::run(command)),
        Commands::Telegram { command } => std::process::exit(telegram::run(command)),
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgentKind {
    Claude,
    Codex,
    Hermes,
}

#[derive(Debug, Clone)]
struct ProcessInfo {
    pid: u32,
    ppid: u32,
    /// argv[0] whole. `ps` cut it to 16 characters (comm), and splitting its
    /// args on spaces broke a path like the Claude Code that Claude Desktop
    /// runs from "Application Support", so those sessions went unseen. Not
    /// the executable file: Claude Code's binary also runs its bundled
    /// `ugrep` under that name.
    arg0: String,
    /// argv joined with spaces, on one line, as `ps -o args` shows it.
    args: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum AgentState {
    Attention,
    Working,
    Idle,
}

impl AgentState {
    fn priority(self) -> u8 {
        match self {
            AgentState::Attention => 0,
            AgentState::Working => 1,
            AgentState::Idle => 2,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct AgentListItem {
    pid: u32,
    kind: String,
    project: String,
    branch: String,
    cwd: String,
    state: AgentState,
    /// Claude Code: the session's name (/rename) and its profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    age_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attention_reason: Option<String>,
    /// Auto-resume status of an agent cut off by a network drop.
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_note: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tasks: Vec<AgentTask>,
}

/// A Bash tool command the agent started that is still running: a
/// background task after the turn ended, or the current tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct AgentTask {
    pid: u32,
    command: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ProjectInfo {
    project: String,
    branch: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaudeAttentionStatus {
    Waiting,
    NotWaiting,
}

/// Every process, read from the kernel (libproc) like `ps` does but without
/// spawning it: on a busy Mac (a thousand processes, a dozen agents)
/// `ps -eo args` took most of a second, and every hook, so every tool call
/// of every agent, waited for it.
fn load_process_table() -> Vec<ProcessInfo> {
    let mut reader = ProcessReader::new();
    all_pids()
        .into_iter()
        .filter_map(|pid| reader.read(pid))
        .collect()
}

/// The processes under `root`, itself included, reading arguments only for
/// those: the Stop hook and the stale-marker sweep look at one agent's tree,
/// not at the thousand processes of a busy Mac.
fn load_process_subtree(root: u32) -> Vec<ProcessInfo> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for pid in all_pids() {
        if let Some(info) = bsd_info(pid) {
            children.entry(info.pbi_ppid).or_default().push(pid);
        }
    }
    let mut reader = ProcessReader::new();
    let mut seen = HashSet::new();
    let mut pending = vec![root];
    let mut processes = Vec::new();
    while let Some(pid) = pending.pop() {
        if !seen.insert(pid) {
            continue;
        }
        processes.extend(reader.read(pid));
        pending.extend(children.get(&pid).into_iter().flatten().copied());
    }
    processes
}

fn agent_kind_of(pid: u32) -> Option<AgentKind> {
    ProcessReader::new()
        .read(pid)
        .and_then(|process| classify_agent_process(&process))
}

fn all_pids() -> Vec<u32> {
    let count = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    // Room for processes started between the two calls
    let mut pids = vec![0 as libc::pid_t; count as usize + 64];
    let written = unsafe {
        libc::proc_listallpids(
            pids.as_mut_ptr() as *mut libc::c_void,
            (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    pids.truncate(written.max(0) as usize);
    pids.into_iter()
        .filter(|&pid| pid > 0)
        .map(|pid| pid as u32)
        .collect()
}

/// Reads processes one by one, reusing the argument buffer (`kern.argmax`,
/// 1 MB) across a whole table.
struct ProcessReader {
    uid: libc::uid_t,
    args_buffer: Vec<u8>,
}

impl ProcessReader {
    fn new() -> Self {
        Self {
            uid: unsafe { libc::getuid() },
            args_buffer: vec![0; argument_space()],
        }
    }

    fn read(&mut self, pid: u32) -> Option<ProcessInfo> {
        let info = bsd_info(pid)?;
        // Other users' arguments are off limits (and never agents); a zombie
        // has none left.
        let argv = (info.pbi_uid == self.uid)
            .then(|| read_argv(pid, &mut self.args_buffer))
            .flatten()
            .filter(|argv| !argv.is_empty())
            .unwrap_or_else(|| vec![c_chars_to_string(&info.pbi_comm)]);
        Some(ProcessInfo {
            pid,
            ppid: info.pbi_ppid,
            arg0: one_line(&argv[0]),
            args: one_line(&argv.join(" ")),
        })
    }
}

/// Arguments keep the newlines and tabs of inline scripts; `ps` showed them
/// on one line, and so does the menu.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
            size,
        )
    };
    (written == size).then_some(info)
}

fn c_chars_to_string(chars: &[libc::c_char]) -> String {
    let bytes = chars
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect::<Vec<_>>();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Size of the largest argument area (`kern.argmax`).
fn argument_space() -> usize {
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    let mut argmax: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            &mut argmax as *mut libc::c_int as *mut libc::c_void,
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    if status == 0 && argmax > 0 {
        argmax as usize
    } else {
        1 << 20
    }
}

fn read_argv(pid: u32, buffer: &mut [u8]) -> Option<Vec<String>> {
    let size = read_procargs(pid, buffer)?;
    parse_procargs(&buffer[..size])
}

/// One variable of a process's environment (only the user's own processes
/// are readable), e.g. the CLAUDE_CONFIG_DIR a session was started with.
fn read_environment_variable(pid: u32, name: &str) -> Option<String> {
    let mut buffer = vec![0u8; argument_space()];
    let size = read_procargs(pid, &mut buffer)?;
    parse_procargs_variable(&buffer[..size], name)
}

/// `KERN_PROCARGS2` into the buffer; its size.
fn read_procargs(pid: u32, buffer: &mut [u8]) -> Option<usize> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size = buffer.len();
    let status = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr() as *mut libc::c_void,
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    (status == 0).then_some(size)
}

/// `KERN_PROCARGS2`: argc, the executable path, NUL padding, then the
/// NUL-terminated arguments, then the environment. Gives argc and the
/// strings from the first argument on.
fn procargs_strings(buffer: &[u8]) -> Option<(usize, impl Iterator<Item = &[u8]>)> {
    let argc = i32::from_ne_bytes(buffer.get(..4)?.try_into().ok()?);
    let rest = &buffer[4..];
    let path_end = rest.iter().position(|&b| b == 0)?;
    let rest = &rest[path_end..];
    let args_start = rest.iter().position(|&b| b != 0)?;
    Some((argc.max(0) as usize, rest[args_start..].split(|&b| b == 0)))
}

fn parse_procargs(buffer: &[u8]) -> Option<Vec<String>> {
    let (argc, strings) = procargs_strings(buffer)?;
    Some(
        strings
            .take(argc)
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect(),
    )
}

fn parse_procargs_variable(buffer: &[u8], name: &str) -> Option<String> {
    let (argc, strings) = procargs_strings(buffer)?;
    let prefix = format!("{name}=");
    strings
        .skip(argc)
        .take_while(|entry| !entry.is_empty())
        .find_map(|entry| entry.strip_prefix(prefix.as_bytes()))
        .map(|value| String::from_utf8_lossy(value).into_owned())
}

/// %CPU like `ps` shows it: the sum of the threads' recent CPU usage, read
/// from libproc (`ps -p` took half a second on a busy Mac). None when the
/// process is gone or belongs to another user.
fn process_cpu_percent(pid: u32) -> Option<f32> {
    const PROC_PIDLISTTHREADS: libc::c_int = 6;
    const TH_USAGE_SCALE: f32 = 1000.0;
    let mut task: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let task_size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTASKINFO,
            0,
            &mut task as *mut libc::proc_taskinfo as *mut libc::c_void,
            task_size,
        )
    };
    if written != task_size {
        return None;
    }
    // Room for threads started in between
    let mut threads = vec![0u64; task.pti_threadnum.max(0) as usize + 16];
    let bytes = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            PROC_PIDLISTTHREADS,
            0,
            threads.as_mut_ptr() as *mut libc::c_void,
            (threads.len() * std::mem::size_of::<u64>()) as libc::c_int,
        )
    };
    if bytes <= 0 {
        return None;
    }
    threads.truncate(bytes as usize / std::mem::size_of::<u64>());
    let size = std::mem::size_of::<libc::proc_threadinfo>() as libc::c_int;
    let usage: i64 = threads
        .iter()
        .filter_map(|&thread| {
            let mut info: libc::proc_threadinfo = unsafe { std::mem::zeroed() };
            let written = unsafe {
                libc::proc_pidinfo(
                    pid as libc::c_int,
                    libc::PROC_PIDTHREADINFO,
                    thread,
                    &mut info as *mut libc::proc_threadinfo as *mut libc::c_void,
                    size,
                )
            };
            (written == size).then_some(info.pth_cpu_usage as i64)
        })
        .sum();
    Some(usage as f32 / TH_USAGE_SCALE * 100.0)
}

fn executable_basename(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

fn executable_name_is(token: &str, expected: &str) -> bool {
    let basename = executable_basename(token);
    basename == expected || basename == format!("{}.exe", expected)
}

/// argv[0] whole, then the rest of the arguments split on whitespace.
fn process_tokens(process: &ProcessInfo) -> Vec<&str> {
    match process.args.strip_prefix(process.arg0.as_str()) {
        Some(rest) if !process.arg0.is_empty() => std::iter::once(process.arg0.as_str())
            .chain(rest.split_whitespace())
            .collect(),
        _ => process.args.split_whitespace().collect(),
    }
}

fn codex_command_index(tokens: &[&str]) -> Option<usize> {
    tokens
        .iter()
        .position(|token| executable_name_is(token, "codex"))
}

/// Codex options whose value follows as a separate token.
const CODEX_VALUE_OPTIONS: [&str; 16] = [
    "-c",
    "--config",
    "-m",
    "--model",
    "-p",
    "--profile",
    "-C",
    "--cd",
    "-s",
    "--sandbox",
    "-a",
    "--ask-for-approval",
    "-i",
    "--image",
    "--enable",
    "--disable",
];

/// Codex's background services, not sessions: the `app-server` of the
/// desktop app and of the managed daemon (which runs the CLI sessions' turns
/// and hooks since Codex 0.160), and the cloud `exec-server`.
const CODEX_SERVICE_SUBCOMMANDS: [&str; 2] = ["app-server", "exec-server"];

/// The first positional argument after `codex`, skipping options and their
/// values (the desktop app runs `codex -c key=value app-server`).
fn codex_subcommand<'a>(tokens: &[&'a str]) -> Option<&'a str> {
    let mut rest = tokens.iter().skip(codex_command_index(tokens)? + 1);
    while let Some(token) = rest.next() {
        if CODEX_VALUE_OPTIONS.contains(token) {
            rest.next();
        } else if !token.starts_with('-') {
            return Some(token);
        }
    }
    None
}

fn is_codex_service(tokens: &[&str]) -> bool {
    codex_subcommand(tokens).is_some_and(|sub| CODEX_SERVICE_SUBCOMMANDS.contains(&sub))
}

fn is_codex_wrapper_process(process: &ProcessInfo) -> bool {
    let tokens = process_tokens(process);
    tokens
        .first()
        .map(|arg0| executable_name_is(arg0, "node"))
        .unwrap_or(false)
        && tokens
            .get(1)
            .map(|arg1| executable_name_is(arg1, "codex"))
            .unwrap_or(false)
        && !is_codex_service(&tokens)
}

fn is_codex_native_process(process: &ProcessInfo) -> bool {
    let tokens = process_tokens(process);
    let arg0 = tokens.first().copied().unwrap_or(&process.arg0);
    executable_name_is(arg0, "codex") && !is_codex_service(&tokens)
}

fn is_python_executable(token: &str) -> bool {
    let basename = executable_basename(token);
    basename == "python" || basename == "python3" || basename == "Python"
}

fn is_hermes_python_module(tokens: &[&str]) -> bool {
    tokens.windows(2).any(|window| {
        window[0] == "-m" && (window[1] == "hermes_cli.main" || window[1] == "hermes")
    })
}

fn is_hermes_process(process: &ProcessInfo) -> bool {
    let tokens = process_tokens(process);
    let arg0 = tokens.first().copied().unwrap_or(&process.arg0);

    executable_name_is(arg0, "hermes")
        || (is_python_executable(arg0) && is_hermes_python_module(&tokens))
}

/// Claude Code's native installer keeps each release at
/// `…/claude/versions/<version>`. Agent-team teammates (and sessions
/// relaunched after an update) run that file directly, so the process is
/// named after the version, not `claude`.
fn is_claude_versioned_binary(token: &str) -> bool {
    let path = Path::new(token);
    let is_version = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(|c: char| c.is_ascii_digit()));
    let versions_dir = path.parent();
    is_version
        && versions_dir.and_then(Path::file_name) == Some("versions".as_ref())
        && versions_dir.and_then(Path::parent).and_then(Path::file_name)
            == Some("claude".as_ref())
}

fn classify_agent_process(process: &ProcessInfo) -> Option<AgentKind> {
    let tokens = process_tokens(process);
    let arg0 = tokens.first().copied().unwrap_or(&process.arg0);

    if executable_name_is(arg0, "claude") || is_claude_versioned_binary(arg0) {
        // Chrome launches `claude --chrome-native-host` as the browser
        // extension's messaging bridge: a helper, not a session.
        if tokens.contains(&"--chrome-native-host") {
            return None;
        }
        return Some(AgentKind::Claude);
    }

    if is_codex_native_process(process) || is_codex_wrapper_process(process) {
        return Some(AgentKind::Codex);
    }

    if is_hermes_process(process) {
        return Some(AgentKind::Hermes);
    }

    None
}

fn hermes_profile_from_args(args: &str) -> Option<String> {
    let mut tokens = args.split_whitespace();
    while let Some(token) = tokens.next() {
        if token == "--profile" {
            return tokens
                .next()
                .filter(|profile| !profile.is_empty())
                .map(ToOwned::to_owned);
        }
        if let Some(profile) = token.strip_prefix("--profile=") {
            if !profile.is_empty() {
                return Some(profile.to_string());
            }
        }
    }
    None
}

fn is_hermes_gateway_process(process: &ProcessInfo) -> bool {
    let tokens = process_tokens(process);
    tokens
        .windows(2)
        .any(|window| window[0] == "gateway" && window[1] == "run")
}

fn hermes_project_name(process: &ProcessInfo) -> Option<String> {
    if classify_agent_process(process) != Some(AgentKind::Hermes) {
        return None;
    }

    hermes_profile_from_args(&process.args)
        .or_else(|| is_hermes_gateway_process(process).then(|| "default".to_string()))
}

fn select_agent_processes(processes: &[ProcessInfo]) -> Vec<ProcessInfo> {
    let codex_native_parents: HashSet<u32> = processes
        .iter()
        .filter(|process| is_codex_native_process(process))
        .map(|process| process.ppid)
        .collect();
    let mut seen_pids = HashSet::new();
    let mut agents = processes
        .iter()
        .filter(|process| match classify_agent_process(process) {
            Some(AgentKind::Claude) => true,
            Some(AgentKind::Codex) => {
                !(is_codex_wrapper_process(process) && codex_native_parents.contains(&process.pid))
            }
            Some(AgentKind::Hermes) => true,
            None => false,
        })
        .filter(|process| seen_pids.insert(process.pid))
        .cloned()
        .collect::<Vec<_>>();
    agents.sort_by_key(|process| process.pid);
    agents
}

/// Walks up from the hook process only: hooks run on every tool call, and
/// reading the whole process table there is what made them slow.
fn find_agent_ancestor() -> Option<u32> {
    let mut reader = ProcessReader::new();
    let this_pid = std::process::id();
    let mut current_pid = this_pid;

    for _ in 0..20 {
        let Some(process) = reader.read(current_pid) else {
            break;
        };

        if current_pid != this_pid {
            if classify_agent_process(&process).is_some() {
                return Some(current_pid);
            }
            // Since Codex 0.160 the CLI hands its turns to a shared
            // `codex app-server` daemon, which runs the hooks: the session's
            // terminal process is not among our ancestors.
            if is_codex_service(&process_tokens(&process)) {
                return Some(codex_hook_session_pid(&load_process_table(), current_pid));
            }
        }

        if process.ppid == 0 || process.ppid == current_pid {
            break;
        }
        current_pid = process.ppid;
    }

    Some(std::os::unix::process::parent_id())
}

fn read_hook_input() -> Option<serde_json::Value> {
    let mut input = String::new();
    use std::io::Read as _;
    std::io::stdin().read_to_string(&mut input).ok()?;
    serde_json::from_str(&input).ok()
}

/// The terminal session a hook run by the Codex daemon belongs to. The hook
/// JSON gives the session id and its cwd. A session's first hook picks,
/// among the Codex processes in that cwd not tied to another live session,
/// the busiest one (a working TUI redraws its timer); later hooks reuse that
/// choice. With no such process (a desktop-app thread), the service itself
/// holds the marker so the Mac still stays awake.
fn codex_hook_session_pid(processes: &[ProcessInfo], service_pid: u32) -> u32 {
    let Some(hook) = read_hook_input() else {
        return service_pid;
    };
    let field = |name: &str| hook.get(name).and_then(|value| value.as_str());
    let (Some(session), Some(cwd)) = (field("session_id"), field("cwd")) else {
        return service_pid;
    };

    let sessions_dir = runtime_dir::codex_sessions_dir();
    let claims = live_codex_session_claims(&sessions_dir, processes);
    if let Some(&pid) = claims.get(session) {
        return pid;
    }

    let taken: HashSet<u32> = claims.values().copied().collect();
    let codex_pids = select_agent_processes(processes)
        .into_iter()
        .filter(|process| classify_agent_process(process) == Some(AgentKind::Codex))
        .map(|process| process.pid)
        .filter(|pid| !taken.contains(pid))
        .collect::<Vec<_>>();
    let session_dir = fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd));
    let in_session_dir = get_process_cwds(&codex_pids)
        .into_iter()
        .filter(|(_, process_cwd)| {
            fs::canonicalize(process_cwd).unwrap_or_else(|_| PathBuf::from(process_cwd))
                == session_dir
        })
        .map(|(pid, _)| pid)
        .collect::<Vec<_>>();
    let Some(pid) = busiest_pid(&in_session_dir, &process_cpu_by_pid(&in_session_dir)) else {
        return service_pid;
    };

    // The session log lets auto-resume spot turns that failed on a network drop.
    if is_codex_session_id(session) && fs::create_dir_all(&sessions_dir).is_ok() {
        let log = field("transcript_path").unwrap_or_default();
        let _ = fs::write(sessions_dir.join(session), format!("{}\n{}", pid, log));
    }
    pid
}

/// Session → terminal process (first line) and session log (second line)
/// choices still valid (process alive and still a Codex session); stale
/// ones are deleted on the way.
fn live_codex_session_claims(sessions_dir: &Path, processes: &[ProcessInfo]) -> HashMap<String, u32> {
    let codex_pids: HashSet<u32> = processes
        .iter()
        .filter(|process| classify_agent_process(process) == Some(AgentKind::Codex))
        .map(|process| process.pid)
        .collect();
    let mut claims = HashMap::new();
    for entry in fs::read_dir(sessions_dir).into_iter().flatten().flatten() {
        let session = entry.file_name().to_string_lossy().into_owned();
        let pid = fs::read_to_string(entry.path())
            .ok()
            .and_then(|content| content.lines().next()?.trim().parse::<u32>().ok());
        match pid {
            Some(pid) if codex_pids.contains(&pid) => {
                claims.insert(session, pid);
            }
            _ => {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    claims
}

/// Codex session ids are UUIDs; anything else is not used as a file name.
fn is_codex_session_id(session: &str) -> bool {
    !session.is_empty() && session.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// Highest CPU first, then the newest process (highest pid) on a tie.
fn busiest_pid(pids: &[u32], cpu: &HashMap<u32, f32>) -> Option<u32> {
    pids.iter().copied().max_by(|a, b| {
        let cpu_a = cpu.get(a).copied().unwrap_or(0.0);
        let cpu_b = cpu.get(b).copied().unwrap_or(0.0);
        cpu_a.total_cmp(&cpu_b).then(a.cmp(b))
    })
}

fn ensure_pids_dir() -> Result<()> {
    fs::create_dir_all(runtime_dir::pids_dir()).context("Failed to create PIDs directory")?;
    Ok(())
}

/// The marker holds the agent's own words ("Claude needs your permission to
/// use Bash") so the menu can say why the agent is waiting.
fn set_attention_marker(pid: u32, message: &str) {
    if fs::create_dir_all(runtime_dir::attention_dir()).is_ok() {
        let _ = fs::write(runtime_dir::attention_dir().join(pid.to_string()), message);
    }
}

fn clear_attention_marker(pid: u32) {
    let _ = fs::remove_file(runtime_dir::attention_dir().join(pid.to_string()));
}

fn parse_claude_attention_status(content: &str) -> Option<ClaudeAttentionStatus> {
    let status = serde_json::from_str::<serde_json::Value>(content)
        .ok()?
        .get("status")?
        .as_str()?
        .trim()
        .to_ascii_lowercase();

    match status.as_str() {
        "waiting" | "attention" | "needs_attention" | "needs-attention" => {
            Some(ClaudeAttentionStatus::Waiting)
        }
        "busy" | "idle" => Some(ClaudeAttentionStatus::NotWaiting),
        _ => None,
    }
}

/// Each session writes its state under its own profile (CLAUDE_CONFIG_DIR).
/// A reused PID can leave a stale file in another profile, so the most
/// recently written one wins.
fn claude_attention_status(home: &Path, pid: u32) -> Option<ClaudeAttentionStatus> {
    claude_session_file(home, pid).and_then(|content| parse_claude_attention_status(&content))
}

/// Claude Code's own record of a session (`<profile>/sessions/<pid>.json`).
fn claude_session_file(home: &Path, pid: u32) -> Option<String> {
    claude_config_dirs(home)
        .into_iter()
        .map(|dir| dir.join("sessions").join(format!("{pid}.json")))
        .filter_map(|path| Some((fs::metadata(&path).ok()?.modified().ok()?, path)))
        .max_by_key(|(modified, _)| *modified)
        .and_then(|(_, path)| fs::read_to_string(path).ok())
}

/// The session's name: the one given with /rename, else the one Claude
/// Code made up (from the folder or the conversation).
fn claude_session_name(home: &Path, pid: u32) -> Option<String> {
    let content = claude_session_file(home, pid)?;
    let record: serde_json::Value = serde_json::from_str(&content).ok()?;
    let name = record.get("name")?.as_str()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// A Claude Code profile (CLAUDE_CONFIG_DIR), its account and its sessions.
#[derive(Debug, Clone, Serialize)]
struct ProfileSummary {
    name: String,
    dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    sessions: usize,
}

fn profile_summaries(home: &Path, agents: &[AgentListItem]) -> Vec<ProfileSummary> {
    claude_config_dirs(home)
        .into_iter()
        .map(|dir| {
            let name = claude_profiles::profile_label(home, &dir);
            ProfileSummary {
                sessions: agents.iter().filter(|agent| agent.profile.as_deref() == Some(name.as_str())).count(),
                account: claude_profiles::profile_account(home, &dir),
                dir: dir
                    .strip_prefix(home)
                    .map(|rest| format!("~/{}", rest.display()))
                    .unwrap_or_else(|_| dir.display().to_string()),
                name,
            }
        })
        .collect()
}

fn should_keep_attention_marker(
    marker_age_secs: u64,
    claude_status: Option<ClaudeAttentionStatus>,
) -> bool {
    if marker_age_secs <= ATTENTION_RECONCILE_GRACE_SECS {
        return true;
    }

    match claude_status {
        Some(ClaudeAttentionStatus::Waiting) => true,
        Some(ClaudeAttentionStatus::NotWaiting) => false,
        None => marker_age_secs < ATTENTION_FALLBACK_EXPIRY_SECS,
    }
}

/// Live agents currently waiting for user input, with the reason they gave.
/// Claude Code's own session status wins after a short hook/update grace
/// period; other agents retain fresh markers but cannot stay stuck
/// indefinitely.
fn attention_reasons(processes: &[ProcessInfo]) -> HashMap<u32, String> {
    let mut reasons = HashMap::new();
    let process_by_pid = processes
        .iter()
        .map(|process| (process.pid, process))
        .collect::<HashMap<_, _>>();
    let home = resolve_user_home().ok();

    if let Ok(entries) = fs::read_dir(runtime_dir::attention_dir()) {
        for entry in entries.filter_map(|e| e.ok()) {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if !is_process_alive(pid) {
                let _ = fs::remove_file(entry.path());
                continue;
            }

            let Some(process) = process_by_pid.get(&pid).copied() else {
                let _ = fs::remove_file(entry.path());
                continue;
            };
            let Some(kind) = classify_agent_process(process) else {
                let _ = fs::remove_file(entry.path());
                continue;
            };

            let marker_age = get_file_age(&entry.path()).unwrap_or(ATTENTION_FALLBACK_EXPIRY_SECS);
            let status = (kind == AgentKind::Claude)
                .then_some(())
                .and(home.as_deref())
                .and_then(|home| claude_attention_status(home, pid));

            if should_keep_attention_marker(marker_age, status) {
                let reason = fs::read_to_string(entry.path()).unwrap_or_default();
                reasons.insert(pid, reason.trim().to_string());
            } else {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    reasons
}

fn get_pid_file(pid: u32) -> PathBuf {
    runtime_dir::pids_dir().join(pid.to_string())
}

fn working_pid_ages() -> HashMap<u32, u64> {
    let mut working = HashMap::new();
    if let Ok(entries) = fs::read_dir(runtime_dir::pids_dir()) {
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            working.insert(pid, get_file_age(&entry.path()).unwrap_or(0));
        }
    }
    working
}

fn count_active_pids() -> usize {
    let working = fs::read_dir(runtime_dir::pids_dir())
        .map(|entries| entries.filter_map(|e| e.ok()).count())
        .unwrap_or(0);
    working + auto_resume::keep_awake_count()
}

fn set_sleep_disabled(disabled: bool) -> Result<()> {
    let value = if disabled { "1" } else { "0" };
    let output = Command::new("sudo")
        .args(["pmset", "-a", "disablesleep", value])
        .output()
        .context("Failed to run pmset")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        logging::log(&format!(
            "[pmset] Failed to set disablesleep={}: {}",
            value,
            stderr.trim()
        ));
    }
    Ok(())
}

fn sleep_prevention_enabled_from_settings() -> bool {
    settings::AppSettings::load().sleep_prevention.enabled
}

fn sync_sleep_state(source: &str, manual_enabled: bool) -> Result<()> {
    sync_sleep_state_impl(source, manual_enabled, false)
}

/// `interactive`: the sync was triggered by a direct user action (popover
/// toggle), where lid-closed does NOT mean "user walked away" — a docked
/// clamshell Mac must not be force-slept mid-click.
fn sync_sleep_state_impl(source: &str, manual_enabled: bool, interactive: bool) -> Result<()> {
    let active = count_active_pids();
    let sleep_disabled = is_sleep_disabled();
    let thermal_warning = check_thermal_warning();
    let prevention = settings::AppSettings::load().sleep_prevention;
    let force = prevention.force;
    // Battery last: it spawns pmset, only worth it when something wants the Mac awake
    let should_prevent = !thermal_warning
        && !prevention.sleep_until_user_returns
        && wants_awake(force, manual_enabled, active)
        && !on_low_battery(prevention.low_battery_sleep);

    if should_prevent && !sleep_disabled {
        set_sleep_disabled(true)?;
        logging::log(&format!(
            "[{}] Sleep disabled (active PIDs: {}, force: {})",
            source,
            active,
            force.as_str()
        ));
    } else if !should_prevent && sleep_disabled {
        if interactive {
            set_sleep_disabled(false)?;
        } else {
            enable_sleep_and_trigger_if_lid_closed()?;
        }
        logging::log(&format!("[{}] Sleep re-enabled", source));
    }

    Ok(())
}

/// Whether the mode asks to keep the Mac awake, safety overrides aside.
fn wants_awake(force: settings::SleepOverride, manual_enabled: bool, active: usize) -> bool {
    match force {
        settings::SleepOverride::ForceAwake => true,
        settings::SleepOverride::ForceSleep => false,
        settings::SleepOverride::SleepWhenDone => active > 0,
        settings::SleepOverride::Auto => manual_enabled && active > 0,
    }
}

fn menubar_sync_sleep() {
    let manual_enabled = MANUAL_SLEEP_PREVENTION.load(Ordering::SeqCst);
    let _ = sync_sleep_state("sync", manual_enabled);
    sleep_when_done_tick();
    bedtime_tick();
    low_battery_tick(manual_enabled);
}

/// Covers the gap between an agent's turns (and the Stop hook racing the
/// next prompt) so "Sleep when done" never fires mid-session.
const SLEEP_WHEN_DONE_GRACE: Duration = Duration::from_secs(30);

/// When "Sleep when done" first saw no agent working; reset whenever one is.
static ALL_DONE_SINCE: Mutex<Option<Instant>> = Mutex::new(None);

/// "Sleep when done": once every agent has been done for the grace period and
/// nobody is using the Mac, fall back to Auto and put the Mac to sleep. Past
/// the optional time limit it does so even while agents still work. Runs
/// only in the long-lived app process so the grace timer survives ticks.
fn sleep_when_done_tick() {
    let mut all_done_since = ALL_DONE_SINCE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app_settings = settings::AppSettings::load();

    if app_settings.sleep_prevention.sleep_until_user_returns {
        // Sleep happened with no input for a minute: any input now is fresh,
        // whether or not the idle counter ran during sleep.
        if seconds_since_last_user_input() < RECENT_INPUT_SECS {
            app_settings.sleep_prevention.sleep_until_user_returns = false;
            if app_settings.save().is_ok() {
                logging::log("[when-done] Someone is back, agents keep the Mac awake again");
            }
        }
        return;
    }

    if app_settings.sleep_prevention.force != settings::SleepOverride::SleepWhenDone {
        *all_done_since = None;
        return;
    }

    let agents_working = count_active_pids() > 0;
    let limit_reached = app_settings
        .sleep_prevention
        .sleep_by
        .is_some_and(|sleep_by| unix_now() >= sleep_by);
    if agents_working && !limit_reached {
        *all_done_since = None;
        return;
    }
    if !limit_reached {
        let since = *all_done_since.get_or_insert_with(Instant::now);
        if since.elapsed() < SLEEP_WHEN_DONE_GRACE {
            return;
        }
    }
    // Never put the Mac to sleep under someone using it, limit or not.
    if seconds_since_last_user_input() < RECENT_INPUT_SECS {
        return;
    }
    *all_done_since = None;

    app_settings.sleep_prevention.force = settings::SleepOverride::Auto;
    app_settings.sleep_prevention.sleep_by = None;
    app_settings.sleep_prevention.sleep_until_user_returns = agents_working;
    if let Err(e) = app_settings.save() {
        // Without the fallback to Auto the Mac would be put back to sleep
        // right after every wake.
        logging::log(&format!("[when-done] Failed to reset mode to auto: {}", e));
        return;
    }
    if agents_working {
        // Working agents hold `pmset disablesleep 1`, which sleepnow obeys.
        if let Err(e) = set_sleep_disabled(false) {
            logging::log(&format!("[when-done] Failed to re-enable sleep: {}", e));
        }
        logging::log("[when-done] Time limit reached with agents still working, mode back to auto, sleeping until someone uses the Mac");
    } else {
        logging::log("[when-done] All agents done, mode back to auto, sleeping now");
    }
    force_sleep_now();
}

/// "Nightly sleep": every day from the bedtime on, the first time nobody is
/// using the Mac it goes to sleep, agents working or not (even forced awake),
/// and they can't keep it awake again until someone uses it. A night the Mac
/// already slept (or rebooted) past the bedtime is done.
fn bedtime_tick() {
    let mut app_settings = settings::AppSettings::load();
    let prevention = &app_settings.sleep_prevention;
    let Some(bedtime) = prevention.bedtime.as_deref().and_then(parse_clock_time) else {
        return;
    };
    let now = unix_now();
    let Some(last_bedtime) = last_daily_occurrence(bedtime, now) else {
        return;
    };
    let action = bedtime_action(
        last_bedtime,
        prevention.bedtime_done_at,
        last_wake_or_boot(),
        nobody_at_the_mac,
    );
    if action == BedtimeAction::Wait {
        return;
    }

    app_settings.sleep_prevention.bedtime_done_at = Some(now);
    if action == BedtimeAction::AlreadySlept {
        if let Err(e) = app_settings.save() {
            logging::log(&format!("[bedtime] Failed to save: {}", e));
        }
        return;
    }
    app_settings.sleep_prevention.sleep_until_user_returns = true;
    if app_settings.sleep_prevention.force == settings::SleepOverride::SleepWhenDone {
        app_settings.sleep_prevention.force = settings::SleepOverride::Auto;
        app_settings.sleep_prevention.sleep_by = None;
    }
    if let Err(e) = app_settings.save() {
        // Unsaved, the next tick would sleep it again right after a wake
        logging::log(&format!("[bedtime] Failed to save: {}", e));
        return;
    }
    // Working agents hold `pmset disablesleep 1`, which sleepnow obeys.
    if let Err(e) = set_sleep_disabled(false) {
        logging::log(&format!("[bedtime] Failed to re-enable sleep: {}", e));
    }
    logging::log("[bedtime] Bedtime passed and nobody at the Mac, sleeping until someone uses it");
    force_sleep_now();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BedtimeAction {
    /// No bedtime left to do, or someone is still using the Mac.
    Wait,
    /// The Mac slept (or rebooted) since the bedtime: that night is done.
    AlreadySlept,
    SleepNow,
}

/// `nobody_there` runs last: it spawns pmset.
fn bedtime_action(
    last_bedtime: u64,
    done_at: Option<u64>,
    last_wake: Option<u64>,
    nobody_there: impl FnOnce() -> bool,
) -> BedtimeAction {
    if done_at.is_some_and(|done_at| done_at >= last_bedtime) {
        BedtimeAction::Wait
    } else if last_wake.is_some_and(|wake| wake > last_bedtime) {
        BedtimeAction::AlreadySlept
    } else if nobody_there() {
        BedtimeAction::SleepNow
    } else {
        BedtimeAction::Wait
    }
}

/// Don't retry `pmset sleepnow` more often than this for low battery.
const LOW_BATTERY_RETRY: Duration = Duration::from_secs(120);

static LOW_BATTERY_SLEPT_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// On battery at or below the threshold, sync_sleep_state already stops
/// preventing sleep; this also puts the Mac to sleep when the mode wanted it
/// awake (Claude Code's own `caffeinate` would otherwise hold it up) and
/// nobody is using it.
fn low_battery_tick(manual_enabled: bool) {
    let prevention = settings::AppSettings::load().sleep_prevention;
    let Some(threshold) = prevention.low_battery_sleep else {
        return;
    };
    if !wants_awake(prevention.force, manual_enabled, count_active_pids()) {
        return;
    }
    let mut slept_at = LOW_BATTERY_SLEPT_AT
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if slept_at.is_some_and(|at| at.elapsed() < LOW_BATTERY_RETRY) {
        return;
    }
    if seconds_since_last_user_input() < RECENT_INPUT_SECS {
        return;
    }
    let Some(battery) = read_battery() else {
        return;
    };
    if !battery.is_low(threshold) || !nobody_at_the_mac() {
        return;
    }
    *slept_at = Some(Instant::now());
    logging::log(&format!(
        "[battery] {}% left on battery (limit {}%), sleeping now",
        battery.percent, threshold
    ));
    force_sleep_now();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BatteryState {
    percent: u8,
    on_battery: bool,
}

impl BatteryState {
    fn is_low(&self, threshold: u8) -> bool {
        self.on_battery && self.percent <= threshold
    }
}

fn on_low_battery(threshold: Option<u8>) -> bool {
    threshold.is_some_and(|threshold| read_battery().is_some_and(|battery| battery.is_low(threshold)))
}

/// The internal battery from IOKit's power sources (what `pmset -g batt`
/// shows, without spawning it on every hook). None on a Mac without one.
fn read_battery() -> Option<BatteryState> {
    use io_kit_sys::ps::power_sources::{
        IOPSCopyPowerSourcesInfo, IOPSCopyPowerSourcesList, IOPSGetPowerSourceDescription,
    };
    let info = unsafe { IOPSCopyPowerSourcesInfo() };
    if info.is_null() {
        return None;
    }
    let info = unsafe { CFType::wrap_under_create_rule(info) };
    let sources = unsafe { IOPSCopyPowerSourcesList(info.as_CFTypeRef()) };
    if sources.is_null() {
        return None;
    }
    let sources = unsafe { CFArray::<CFType>::wrap_under_create_rule(sources) };
    sources.iter().find_map(|source| {
        let description =
            unsafe { IOPSGetPowerSourceDescription(info.as_CFTypeRef(), source.as_CFTypeRef()) };
        if description.is_null() {
            return None;
        }
        let description =
            unsafe { CFDictionary::<CFString, CFType>::wrap_under_get_rule(description) };
        if dictionary_string(&description, "Type").as_deref() != Some("InternalBattery") {
            return None;
        }
        let current = dictionary_number(&description, "Current Capacity")?;
        let max = dictionary_number(&description, "Max Capacity").filter(|&max| max > 0)?;
        Some(BatteryState {
            percent: (current * 100 / max).clamp(0, 100) as u8,
            on_battery: dictionary_string(&description, "Power Source State").as_deref()
                == Some("Battery Power"),
        })
    })
}

fn dictionary_number(dictionary: &CFDictionary<CFString, CFType>, key: &'static str) -> Option<i64> {
    dictionary
        .find(CFString::from_static_string(key))?
        .downcast::<CFNumber>()?
        .to_i64()
}

fn dictionary_string(
    dictionary: &CFDictionary<CFString, CFType>,
    key: &'static str,
) -> Option<String> {
    dictionary
        .find(CFString::from_static_string(key))?
        .downcast::<CFString>()
        .map(|value| value.to_string())
}

/// An IOKit "copy" call that fills a dictionary the caller then owns.
fn copied_dictionary(
    copy: unsafe extern "C" fn(*mut CFDictionaryRef) -> i32,
) -> Option<CFDictionary<CFString, CFType>> {
    let mut dictionary: CFDictionaryRef = ptr::null();
    let status = unsafe { copy(&mut dictionary) };
    (status == 0 && !dictionary.is_null())
        .then(|| unsafe { CFDictionary::wrap_under_create_rule(dictionary) })
}

/// No input for a minute, and no video or presentation keeping the display
/// on (someone watching a film doesn't touch the trackpad either).
fn nobody_at_the_mac() -> bool {
    seconds_since_last_user_input() >= RECENT_INPUT_SECS && !display_kept_awake()
}

/// The system-wide PreventUserIdleDisplaySleep assertion (`pmset -g
/// assertions`), held by video players and presentations.
fn display_kept_awake() -> bool {
    copied_dictionary(IOPMCopyAssertionsStatus).is_some_and(|status| {
        dictionary_number(&status, "PreventUserIdleDisplaySleep").is_some_and(|level| level > 0)
    })
}

/// When the Mac last woke from sleep or booted (unix seconds).
fn last_wake_or_boot() -> Option<u64> {
    ["kern.waketime", "kern.boottime"]
        .into_iter()
        .filter_map(sysctl_seconds)
        .max()
}

fn sysctl_seconds(name: &str) -> Option<u64> {
    let name = std::ffi::CString::new(name).ok()?;
    let mut value: libc::timeval = unsafe { std::mem::zeroed() };
    let mut size = std::mem::size_of::<libc::timeval>();
    let status = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            &mut value as *mut libc::timeval as *mut libc::c_void,
            &mut size,
            ptr::null_mut(),
            0,
        )
    };
    (status == 0 && value.tv_sec > 0).then_some(value.tv_sec as u64)
}

/// The latest moment at or before `now` when the local clock read
/// `minutes` past midnight (today's, else yesterday's).
fn last_daily_occurrence(minutes: u32, now: u64) -> Option<u64> {
    for days_back in 0..=1 {
        let mut local: libc::tm = unsafe { std::mem::zeroed() };
        let now_t = now as libc::time_t;
        if unsafe { libc::localtime_r(&now_t, &mut local) }.is_null() {
            return None;
        }
        local.tm_mday -= days_back;
        local.tm_hour = (minutes / 60) as i32;
        local.tm_min = (minutes % 60) as i32;
        local.tm_sec = 0;
        local.tm_isdst = -1;
        let occurrence = unsafe { libc::mktime(&mut local) };
        if occurrence >= 0 && occurrence as u64 <= now {
            return Some(occurrence as u64);
        }
    }
    None
}

/// Minutes past midnight in a clock time: `23:30`, `2`, `02:00`, `2h`,
/// `23h30`, `1am`, `11:30 pm`.
fn parse_clock_time(text: &str) -> Option<u32> {
    let text = text.trim().to_lowercase().replace(' ', "");
    let (text, meridiem) = if let Some(rest) = text.strip_suffix("am") {
        (rest, Some(false))
    } else if let Some(rest) = text.strip_suffix("pm") {
        (rest, Some(true))
    } else {
        (text.as_str(), None)
    };
    let (hours, minutes) = match text.split_once([':', 'h']) {
        Some((hours, "")) => (hours, "0"),
        Some((hours, minutes)) => (hours, minutes),
        None => (text, "0"),
    };
    let mut hours: u32 = hours.parse().ok()?;
    let minutes: u32 = minutes.parse().ok()?;
    if minutes >= 60 {
        return None;
    }
    match meridiem {
        Some(_) if hours == 0 || hours > 12 => return None,
        Some(pm) => hours = hours % 12 + if pm { 12 } else { 0 },
        None if hours >= 24 => return None,
        None => {}
    }
    Some(hours * 60 + minutes)
}

fn format_clock_time(minutes: u32) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Minutes in a human duration: `30m`, `90`, `1h`, `1h30`, `1h30m`, `2.5h`,
/// `17 hours`, `20 heures`, `45 min`.
fn parse_duration_minutes(text: &str) -> Option<u64> {
    let mut text = text.trim().to_lowercase().replace([' ', ','], "");
    // Spelled-out units, longest first so "heures" doesn't leave "es" behind
    for (word, unit) in [
        ("heures", "h"), ("heure", "h"), ("hours", "h"), ("hour", "h"), ("hrs", "h"), ("hr", "h"),
        ("minutes", "m"), ("minute", "m"), ("mins", "m"),
    ] {
        text = text.replace(word, unit);
    }
    let strip_minutes = |value: &str| -> Option<u64> {
        let value = value
            .strip_suffix("min")
            .or_else(|| value.strip_suffix('m'))
            .unwrap_or(value);
        if value.is_empty() {
            Some(0)
        } else {
            value.parse().ok()
        }
    };
    let minutes = match text.split_once('h') {
        Some((hours, rest)) => {
            let hours: f64 = hours.parse().ok()?;
            if !hours.is_finite() || hours < 0.0 {
                return None;
            }
            (hours * 60.0).round() as u64 + strip_minutes(rest)?
        }
        None if text.is_empty() => return None,
        None => strip_minutes(&text)?,
    };
    (minutes > 0).then_some(minutes)
}

/// PIDs of every descendant of `pid` in the process table.
fn descendant_pids(processes: &[ProcessInfo], pid: u32) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for process in processes {
        if process.pid != process.ppid {
            children.entry(process.ppid).or_default().push(process.pid);
        }
    }

    let mut stack = vec![pid];
    let mut descendants = Vec::new();
    while let Some(current) = stack.pop() {
        if let Some(kids) = children.get(&current) {
            descendants.extend(kids.iter().copied());
            stack.extend(kids.iter().copied());
        }
    }
    descendants
}

fn process_cpu_by_pid(pids: &[u32]) -> HashMap<u32, f32> {
    pids.iter()
        .filter_map(|&pid| Some((pid, process_cpu_percent(pid)?)))
        .collect()
}

/// Whether the agent process tree is still actively working: the agent
/// itself above the idle threshold, or a descendant (build process, spawned
/// tool) clearly burning CPU. `excluded` removes asp's own hook-invocation
/// chain so the hook shells never count as agent activity.
/// Claude Code runs every Bash tool command through a shell that sources
/// `<config dir>/shell-snapshots/snapshot-*.sh`. One still alive after the
/// turn ended is a background task (a benchmark waiting on the network, a
/// polling `sleep`) even when it uses no CPU. The login shell that writes
/// the snapshot (`SNAPSHOT_FILE=…`) before the first command is not one.
fn is_claude_bash_task(process: &ProcessInfo) -> bool {
    process.args.contains("/shell-snapshots/snapshot-") && !process.args.contains("SNAPSHOT_FILE=")
}

/// The agent's Bash tasks, outermost wrapper only (what it spawns is part of
/// the task).
fn agent_tasks(processes: &[ProcessInfo], agent_pid: u32) -> Vec<AgentTask> {
    let descendants = descendant_pids(processes, agent_pid)
        .into_iter()
        .collect::<HashSet<_>>();
    let task_pids = processes
        .iter()
        .filter(|process| descendants.contains(&process.pid) && is_claude_bash_task(process))
        .map(|process| process.pid)
        .collect::<HashSet<_>>();
    let mut tasks = processes
        .iter()
        .filter(|process| task_pids.contains(&process.pid) && !task_pids.contains(&process.ppid))
        .map(|process| AgentTask {
            pid: process.pid,
            command: claude_task_command(&process.args),
        })
        .collect::<Vec<_>>();
    tasks.sort_by_key(|task| task.pid);
    tasks
}

/// The command Claude asked for, out of its wrapper
/// `zsh -c source <snapshot> … && eval '<command>' < /dev/null && pwd -P >| <file>`,
/// minus a leading `cd <dir> &&` that only repeats the project.
fn claude_task_command(args: &str) -> String {
    let command = args
        .split_once("eval '")
        .and_then(|(_, rest)| rest.rsplit_once('\''))
        .map(|(command, _)| command.replace("'\\''", "'"))
        .unwrap_or_else(|| args.to_string());
    let without_cd = command.strip_prefix("cd ").and_then(|rest| {
        ["&& ", "; "]
            .iter()
            .filter_map(|separator| rest.find(separator).map(|at| at + separator.len()))
            .min()
            .map(|end| rest[end..].trim_start().to_string())
    });
    truncate_chars(without_cd.unwrap_or(command), TASK_COMMAND_MAX_CHARS)
}

/// A task's command is shown on one menu line; scripts passed inline can run
/// to thousands of characters and would bloat every `asp list`.
const TASK_COMMAND_MAX_CHARS: usize = 200;

fn truncate_chars(text: String, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", text[..cut].trim_end()),
        None => text,
    }
}

fn process_tree_is_busy(processes: &[ProcessInfo], pid: u32, excluded: &HashSet<u32>) -> bool {
    if get_process_cpu(pid) >= IDLE_CPU_THRESHOLD {
        return true;
    }
    let descendants = descendant_pids(processes, pid)
        .into_iter()
        .filter(|descendant| !excluded.contains(descendant))
        .collect::<HashSet<_>>();
    if processes
        .iter()
        .any(|process| descendants.contains(&process.pid) && is_claude_bash_task(process))
    {
        return true;
    }
    let descendants = descendants.into_iter().collect::<Vec<_>>();
    process_cpu_by_pid(&descendants)
        .values()
        .any(|&cpu| cpu >= DESCENDANT_BUSY_CPU)
}

/// asp's own PID plus the hook shells between asp and the agent process.
fn own_call_chain(processes: &[ProcessInfo], agent_pid: u32) -> HashSet<u32> {
    let by_pid: HashMap<u32, &ProcessInfo> = processes
        .iter()
        .map(|process| (process.pid, process))
        .collect();
    let mut chain = HashSet::new();
    let mut current = std::process::id();

    for _ in 0..20 {
        if current == agent_pid {
            break;
        }
        chain.insert(current);
        let Some(process) = by_pid.get(&current) else {
            break;
        };
        if process.ppid == 0 || process.ppid == current {
            break;
        }
        current = process.ppid;
    }
    chain
}

fn cleanup_stale_pids() {
    let entries = match fs::read_dir(runtime_dir::pids_dir()) {
        Ok(e) => e,
        Err(_) => return,
    };

    let mut removed = 0;
    let mut total = 0;

    for entry in entries.filter_map(|e| e.ok()) {
        let pid: u32 = match entry.file_name().to_string_lossy().parse() {
            Ok(p) => p,
            Err(_) => continue,
        };

        total += 1;
        let path = entry.path();

        if !is_process_alive(pid) {
            let stopped = marker_is_stopped(&path);
            let elapsed = marker_elapsed_secs(&path);
            if fs::remove_file(&path).is_ok() {
                removed += 1;
                // The turn had finished (deferred notify) and the agent then
                // exited: still deliver the completion notification. Crashed
                // mid-turn ("working") stays silent.
                if stopped {
                    if let Some(elapsed) = elapsed {
                        spool_task_done(pid, elapsed);
                    }
                }
            }
            continue;
        }

        let age = get_file_age(&path).unwrap_or(0);
        if age >= IDLE_TIMEOUT_SECS {
            let processes = load_process_subtree(pid);
            let busy = process_tree_is_busy(&processes, pid, &HashSet::new());
            if !busy || age >= TREE_BUSY_MAX_AGE_SECS {
                let stopped = marker_is_stopped(&path);
                let elapsed = marker_elapsed_secs(&path);
                // Claim by removal before notifying so concurrent cleanup
                // passes (agent loop + daemon) can't double-notify.
                if fs::remove_file(&path).is_ok() {
                    removed += 1;
                    // A "stopped" marker is a deferred end-of-turn: notify
                    // only when the tree really quieted down, not when the
                    // age cap evicts a still-busy one.
                    if stopped && !busy {
                        if let Some(elapsed) = elapsed {
                            spool_task_done(pid, elapsed);
                        }
                    }
                }
            }
        }
    }

    if removed > 0 {
        logging::log(&format!(
            "[cleanup] Removed {}/{} stale PIDs",
            removed, total
        ));
    }
}

fn is_sleep_disabled() -> bool {
    unsafe {
        let service_name = b"IOPMrootDomain\0";
        let matching = IOServiceMatching(service_name.as_ptr() as *const i8);
        if matching.is_null() {
            return false;
        }

        let root_domain = IOServiceGetMatchingService(kIOMasterPortDefault, matching);
        if root_domain == MACH_PORT_NULL {
            return false;
        }

        let key = CFString::new("SleepDisabled");
        let property = IORegistryEntryCreateCFProperty(
            root_domain,
            key.as_concrete_TypeRef(),
            kCFAllocatorDefault,
            0,
        );

        IOObjectRelease(root_domain);

        if property.is_null() {
            return false;
        }

        CFBoolean::wrap_under_create_rule(property as _).into()
    }
}

/// The Mac is throttling for heat, as `pmset -g therm` reports it but read
/// from IOKit instead of spawning pmset on every hook: a thermal warning
/// level is published, or the scheduler gets less than all of the CPU time
/// (100 at normal operation).
fn check_thermal_warning() -> bool {
    const THERMAL_LEVEL_NORMAL: u32 = 0;
    const THERMAL_LEVEL_UNKNOWN: u32 = 255;
    let mut level = THERMAL_LEVEL_NORMAL;
    let warning_level = unsafe { IOPMGetThermalWarningLevel(&mut level) } == 0
        && level != THERMAL_LEVEL_NORMAL
        && level != THERMAL_LEVEL_UNKNOWN;
    warning_level
        || copied_dictionary(IOPMCopyCPUPowerStatus).is_some_and(|status| {
            dictionary_number(&status, "CPU_Scheduler_Limit").is_some_and(|limit| limit < 100)
        })
}

/// A process's working directory, from libproc: `lsof` took tens of
/// milliseconds on every menu refresh and every Codex hook.
fn get_process_cwd(pid: u32) -> Option<String> {
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            &mut info as *mut libc::proc_vnodepathinfo as *mut libc::c_void,
            size,
        )
    };
    if written != size {
        return None;
    }
    let path = c_chars_to_string(info.pvi_cdir.vip_path.as_flattened());
    (!path.is_empty()).then_some(path)
}

fn get_process_cwds(pids: &[u32]) -> HashMap<u32, String> {
    pids.iter()
        .filter_map(|&pid| Some((pid, get_process_cwd(pid)?)))
        .collect()
}

fn path_display_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn resolve_git_dir(repo_root: &Path) -> Option<PathBuf> {
    let marker = repo_root.join(".git");
    if marker.is_dir() {
        return Some(marker);
    }

    let content = fs::read_to_string(marker).ok()?;
    let git_dir = content.trim().strip_prefix("gitdir:")?.trim();
    let git_dir = Path::new(git_dir);
    Some(if git_dir.is_absolute() {
        git_dir.to_path_buf()
    } else {
        repo_root.join(git_dir)
    })
}

fn branch_from_git_head(head: &str) -> String {
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .unwrap_or_default()
        .to_string()
}

fn project_info_from_cwd(cwd: &str) -> ProjectInfo {
    if cwd.is_empty() {
        return ProjectInfo::default();
    }

    let cwd_path = Path::new(cwd);
    let repo_root = cwd_path
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists());
    let project_path = repo_root.unwrap_or(cwd_path);
    let branch = repo_root
        .and_then(resolve_git_dir)
        .and_then(|git_dir| fs::read_to_string(git_dir.join("HEAD")).ok())
        .map(|head| branch_from_git_head(&head))
        .unwrap_or_default();

    ProjectInfo {
        project: path_display_name(project_path),
        branch,
    }
}

fn format_project_location(project: &str, branch: &str) -> String {
    if branch.is_empty() {
        project.to_string()
    } else {
        format!("{} git:({})", project, branch)
    }
}

fn get_git_branch(path: &str) -> Option<String> {
    Command::new("git")
        .args(["-C", path, "branch", "--show-current"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn format_process_location(pid: u32) -> String {
    get_process_cwd(pid)
        .map(|cwd| {
            let dir_name = std::path::Path::new(&cwd)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| cwd.clone());
            match get_git_branch(&cwd) {
                Some(branch) => format!("{} git:({})", dir_name, branch),
                None => dir_name,
            }
        })
        .unwrap_or_else(|| "unknown".to_string())
}

fn cmd_start(pid: Option<u32>) -> Result<()> {
    logging::init_quiet();
    ensure_pids_dir()?;
    let agent_pid = pid
        .or_else(find_agent_ancestor)
        .unwrap_or_else(std::process::id);
    let pid_file = get_pid_file(agent_pid);

    // A marker left in the "stopped" state belongs to the previous turn;
    // recreate it so the task clock (file birthtime) restarts.
    if marker_is_stopped(&pid_file) {
        let _ = fs::remove_file(&pid_file);
    }
    fs::write(&pid_file, "working").context("Failed to write PID file")?;
    // The agent is working again, so it is no longer waiting on the user.
    clear_attention_marker(agent_pid);
    auto_resume::turn_started(agent_pid);

    sync_sleep_state("hook-start", sleep_prevention_enabled_from_settings())
}

/// Mid-turn / post-Stop keep-awake hook: bump the marker's mtime while
/// preserving its content ("stopped" stays armed for the deferred
/// notification) and its inode (the file birthtime is the task clock).
/// Unlike cmd_start it does not clear the attention marker — a background
/// SubagentStop must not wipe a pending "needs you" state.
fn cmd_refresh(pid: Option<u32>) -> Result<()> {
    logging::init_quiet();
    ensure_pids_dir()?;
    let agent_pid = pid
        .or_else(find_agent_ancestor)
        .unwrap_or_else(std::process::id);
    let pid_file = get_pid_file(agent_pid);

    let content = fs::read_to_string(&pid_file).unwrap_or_else(|_| "working".to_string());
    fs::write(&pid_file, content).context("Failed to write PID file")?;

    sync_sleep_state("hook-refresh", sleep_prevention_enabled_from_settings())
}

fn cmd_stop(pid: Option<u32>) -> Result<()> {
    logging::init_quiet();
    let agent_pid = pid
        .or_else(find_agent_ancestor)
        .unwrap_or_else(std::process::id);
    let pid_file = get_pid_file(agent_pid);

    // A Stop hook fires at end-of-turn even while background work (subagent
    // workflows, long builds) is still running in the agent's process tree.
    // Keep the marker (flagged "stopped") while the tree is busy; the stale
    // cleanup removes it — and fires the task-done notification — once the
    // tree quiets down.
    let processes = load_process_subtree(agent_pid);
    let excluded = own_call_chain(&processes, agent_pid);
    if pid_file.exists() && process_tree_is_busy(&processes, agent_pid, &excluded) {
        let _ = fs::write(&pid_file, "stopped");
        logging::log(&format!(
            "[hook-stop] Kept PID {} (process tree still busy)",
            agent_pid
        ));
    } else {
        // Claim by removal before notifying so a concurrent cleanup pass
        // can't deliver the same notification twice.
        let elapsed = marker_elapsed_secs(&pid_file);
        if fs::remove_file(&pid_file).is_ok() {
            if let Some(elapsed) = elapsed {
                spool_task_done(agent_pid, elapsed);
            }
        }
    }
    clear_attention_marker(agent_pid);
    auto_resume::turn_finished(agent_pid);

    sync_sleep_state("hook-stop", sleep_prevention_enabled_from_settings())
}

/// Claude Code "StopFailure" hook: the turn ended on an API error (network
/// drop, overload…) instead of Stop. The turn is over, so the working marker
/// goes like on Stop, without the "finished" notification; auto-resume takes
/// it from there.
fn cmd_interrupted() -> Result<()> {
    logging::init_quiet();
    let hook = read_hook_input().unwrap_or(serde_json::Value::Null);
    let agent_pid = find_agent_ancestor().unwrap_or_else(std::process::id);
    let _ = fs::remove_file(get_pid_file(agent_pid));
    auto_resume::record_claude_failure(agent_pid, &hook);
    sync_sleep_state("hook-interrupted", sleep_prevention_enabled_from_settings())
}

fn on_or_off(state: &str) -> Result<bool> {
    match state {
        "on" => Ok(true),
        "off" => Ok(false),
        other => anyhow::bail!("Unknown state \"{}\": use on or off", other),
    }
}

/// The menu bar app reads it in `asp list`, every 2 s.
fn cmd_menu_icon(state: Option<String>) -> Result<()> {
    let mut app_settings = settings::AppSettings::load();
    if let Some(state) = state {
        app_settings.hide_menu_icon = !on_or_off(&state)?;
        app_settings.save().map_err(anyhow::Error::msg)?;
    }
    println!("Menu bar icon: {}", if app_settings.hide_menu_icon { "off" } else { "on" });
    Ok(())
}

fn cmd_auto_resume(state: Option<String>) -> Result<()> {
    let mut app_settings = settings::AppSettings::load();
    if let Some(state) = state {
        app_settings.auto_resume.enabled = on_or_off(&state)?;
        app_settings.save().map_err(anyhow::Error::msg)?;
    }
    println!(
        "Auto-resume: {}",
        if app_settings.auto_resume.enabled { "on" } else { "off" }
    );
    Ok(())
}

/// Whether a marker was flagged end-of-turn by cmd_stop while its process
/// tree was still busy.
fn marker_is_stopped(path: &Path) -> bool {
    fs::read_to_string(path)
        .map(|content| content == "stopped")
        .unwrap_or(false)
}

/// Age of the task clock: seconds since the marker file was created.
fn marker_elapsed_secs(pid_file: &Path) -> Option<u64> {
    fs::metadata(pid_file)
        .and_then(|m| m.created())
        .ok()?
        .elapsed()
        .ok()
        .map(|d| d.as_secs())
}

/// Notify when a finished task ran long enough that the user likely
/// walked away (short tasks mean they are still watching the terminal).
fn spool_task_done(agent_pid: u32, elapsed_secs: u64) {
    if elapsed_secs < notifications::TASK_DONE_MIN_SECS {
        return;
    }

    let agent_name = agent_kind_of(agent_pid)
        .map(agent_kind_name)
        .unwrap_or("Agent");

    notifications::spool(
        &format!("{} finished", agent_name),
        &format!(
            "Task completed after {}.",
            notifications::format_duration(elapsed_secs)
        ),
        Some(agent_pid),
    );
}

fn agent_kind_name(kind: AgentKind) -> &'static str {
    match kind {
        AgentKind::Claude => "Claude Code",
        AgentKind::Codex => "Codex",
        AgentKind::Hermes => "Hermes",
    }
}

/// Claude Code "Notification" hook: fired when the agent is waiting for
/// input or needs a permission. The hook JSON arrives on stdin.
fn cmd_attention() -> Result<()> {
    logging::init_quiet();

    let message = read_hook_input()
        .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(String::from))
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| "Waiting for your input.".to_string());

    let agent_pid = find_agent_ancestor();
    let agent_name = agent_pid
        .and_then(agent_kind_of)
        .map(agent_kind_name)
        .unwrap_or("Agent");

    if let Some(pid) = agent_pid {
        set_attention_marker(pid, &message);
    }
    notifications::spool(
        &format!("{} needs attention", agent_name),
        &message,
        agent_pid,
    );
    Ok(())
}

fn get_all_agent_processes() -> Vec<ProcessInfo> {
    let processes = load_process_table();
    select_agent_processes(&processes)
}

fn count_agent_processes() -> usize {
    get_all_agent_processes().len()
}

fn get_all_agent_pids() -> Vec<u32> {
    get_all_agent_processes()
        .into_iter()
        .map(|process| process.pid)
        .collect()
}

fn get_inactive_agent_pids() -> Vec<u32> {
    let all_pids = get_all_agent_pids();
    let active_pids: HashSet<u32> = get_instance_items()
        .iter()
        .map(|(pid, _, _, _)| *pid)
        .collect();
    all_pids
        .into_iter()
        .filter(|pid| !active_pids.contains(pid))
        .collect()
}

fn cmd_status() -> Result<()> {
    let sleep_disabled = is_sleep_disabled();
    let active_count = count_active_pids();
    let thermal_warning = check_thermal_warning();
    let agent_count = count_agent_processes();

    println!("Agent Session Pilot v{}", env!("CARGO_PKG_VERSION"));
    println!("==========================================");
    println!("Working instances: {}", active_count);
    println!("Agent processes: {}", agent_count);
    println!(
        "Sleep disabled: {}",
        if sleep_disabled { "Yes" } else { "No" }
    );
    println!(
        "Thermal warning: {}",
        if thermal_warning { "YES!" } else { "No" }
    );

    if active_count > 0 {
        println!("\nActive PIDs:");
        if let Ok(entries) = fs::read_dir(runtime_dir::pids_dir()) {
            for entry in entries.filter_map(|e| e.ok()) {
                let pid: u32 = entry.file_name().to_string_lossy().parse().unwrap_or(0);
                if pid > 0 {
                    let age = get_file_age(&entry.path()).unwrap_or(0);
                    let cpu = get_process_cpu(pid);
                    let alive = is_process_alive(pid);
                    println!(
                        "  PID {}: age={}s, cpu={:.1}%, alive={}",
                        pid, age, cpu, alive
                    );
                }
            }
        }
    }

    Ok(())
}

fn agent_state(is_attention: bool, is_working: bool) -> AgentState {
    if is_attention {
        AgentState::Attention
    } else if is_working {
        AgentState::Working
    } else {
        AgentState::Idle
    }
}

fn build_agent_list_items(
    processes: &[ProcessInfo],
    agent_processes: &[ProcessInfo],
    working: &HashMap<u32, u64>,
    attention: &HashMap<u32, String>,
    cwds: &HashMap<u32, String>,
) -> Vec<AgentListItem> {
    let resume_notes = auto_resume::menu_notes();
    let home = dirs::home_dir().unwrap_or_default();
    let process_by_pid = processes
        .iter()
        .map(|process| (process.pid, process))
        .collect::<HashMap<_, _>>();
    let mut all_pids = agent_processes
        .iter()
        .map(|process| process.pid)
        .collect::<BTreeSet<_>>();
    all_pids.extend(working.keys().copied());
    all_pids.extend(attention.keys().copied());

    let mut project_cache = HashMap::<String, ProjectInfo>::new();
    let mut agents = all_pids
        .into_iter()
        .map(|pid| {
            let process = process_by_pid.get(&pid).copied();
            let cwd = cwds.get(&pid).cloned().unwrap_or_default();
            let mut project_info = project_cache
                .entry(cwd.clone())
                .or_insert_with(|| project_info_from_cwd(&cwd))
                .clone();

            if let Some(project) = process.and_then(hermes_project_name) {
                project_info.project = project;
                // A Hermes gateway's own cwd is the Hermes source checkout,
                // not the configured profile project, so its branch is unrelated.
                project_info.branch.clear();
            }

            let state = agent_state(attention.contains_key(&pid), working.contains_key(&pid));
            let kind = process.and_then(classify_agent_process);
            let claude = kind == Some(AgentKind::Claude);
            AgentListItem {
                pid,
                kind: kind.map(agent_kind_name).unwrap_or("Agent").to_string(),
                project: project_info.project,
                branch: project_info.branch,
                cwd,
                state,
                name: claude.then(|| claude_session_name(&home, pid)).flatten(),
                profile: claude.then(|| {
                    let config_dir = read_environment_variable(pid, "CLAUDE_CONFIG_DIR");
                    claude_profiles::profile_label(&home, &claude_profiles::profile_dir(&home, config_dir.as_deref()))
                }),
                age_secs: (state == AgentState::Working)
                    .then(|| working.get(&pid).copied())
                    .flatten(),
                attention_reason: attention
                    .get(&pid)
                    .filter(|reason| !reason.is_empty())
                    .cloned(),
                resume_note: resume_notes.get(&pid).cloned(),
                tasks: agent_tasks(processes, pid),
            }
        })
        .collect::<Vec<_>>();

    agents.sort_by(|left, right| {
        left.state
            .priority()
            .cmp(&right.state.priority())
            .then_with(|| left.project.cmp(&right.project))
            .then_with(|| left.pid.cmp(&right.pid))
    });
    agents
}

/// `asp sessions`: the menu's view as text, grouped by project.
fn cmd_sessions() {
    let processes = load_process_table();
    let agent_processes = select_agent_processes(&processes);
    let working = working_pid_ages();
    let attention = attention_reasons(&processes);
    let mut all_pids = agent_processes
        .iter()
        .map(|process| process.pid)
        .collect::<BTreeSet<_>>();
    all_pids.extend(working.keys().copied());
    all_pids.extend(attention.keys().copied());
    let cwd_by_pid = get_process_cwds(&all_pids.into_iter().collect::<Vec<_>>());
    let agents = build_agent_list_items(&processes, &agent_processes, &working, &attention, &cwd_by_pid);
    let profiles = profile_summaries(&dirs::home_dir().unwrap_or_default(), &agents);
    print!("{}", format_sessions(&agents, &profiles));
}

fn format_sessions(agents: &[AgentListItem], profiles: &[ProfileSummary]) -> String {
    let mut out = String::new();
    if profiles.iter().any(|profile| profile.account.is_some() || profile.sessions > 0) {
        out.push_str("Claude profiles\n");
        let width = profiles.iter().map(|profile| profile.name.chars().count()).max().unwrap_or(0);
        for profile in profiles {
            let sessions = match profile.sessions {
                0 => "no session".to_string(),
                1 => "1 session".to_string(),
                count => format!("{count} sessions"),
            };
            let account = profile.account.as_deref().unwrap_or("not logged in with an account");
            out.push_str(&format!("  {:width$}  {account}  ·  {sessions}  ·  {}\n", profile.name, profile.dir));
        }
        out.push('\n');
    }
    if agents.is_empty() {
        out.push_str("No agent sessions running.\n");
        return out;
    }
    let mut sorted = agents.iter().collect::<Vec<_>>();
    sorted.sort_by(|left, right| {
        (left.project.to_lowercase(), left.state.priority(), left.name.as_deref().unwrap_or(""), left.pid).cmp(&(
            right.project.to_lowercase(),
            right.state.priority(),
            right.name.as_deref().unwrap_or(""),
            right.pid,
        ))
    });
    let label = |agent: &AgentListItem| agent.name.clone().unwrap_or_else(|| agent.kind.clone());
    let width = sorted.iter().map(|agent| label(agent).chars().count()).max().unwrap_or(0);
    let several_profiles = profiles.len() > 1;
    let profile_width = sorted
        .iter()
        .filter_map(|agent| agent.profile.as_ref())
        .map(|profile| profile.chars().count())
        .max()
        .unwrap_or(0);
    let mut project = None;
    for agent in sorted {
        if project != Some(&agent.project) {
            let title = if agent.project.is_empty() { "Unknown project" } else { agent.project.as_str() };
            out.push_str(&format!("{title}\n"));
            project = Some(&agent.project);
        }
        let state = match agent.state {
            AgentState::Attention => "needs you".to_string(),
            AgentState::Working => match agent.age_secs {
                Some(secs) if secs >= 3600 => format!("working {}h", secs / 3600),
                Some(secs) if secs >= 60 => format!("working {}m", secs / 60),
                _ => "working".to_string(),
            },
            AgentState::Idle => "idle".to_string(),
        };
        let mut details = vec![format!("{state:10}")];
        if several_profiles {
            if let Some(profile) = &agent.profile {
                details.push(format!("{profile:profile_width$}"));
            }
        }
        if !agent.branch.is_empty() {
            details.push(agent.branch.clone());
        }
        details.push(format!("pid {}", agent.pid));
        out.push_str(&format!("  {:width$}  {}\n", label(agent), details.join("  ·  ")));
    }
    out
}

fn cmd_list() -> Result<()> {
    let processes = load_process_table();
    let agent_processes = select_agent_processes(&processes);
    let working = working_pid_ages();
    let attention = attention_reasons(&processes);
    let mut all_pids = agent_processes
        .iter()
        .map(|process| process.pid)
        .collect::<BTreeSet<_>>();
    all_pids.extend(working.keys().copied());
    all_pids.extend(attention.keys().copied());
    let cwd_by_pid = get_process_cwds(&all_pids.into_iter().collect::<Vec<_>>());
    let agents = build_agent_list_items(
        &processes,
        &agent_processes,
        &working,
        &attention,
        &cwd_by_pid,
    );
    let agent_by_pid = agents
        .iter()
        .map(|agent| (agent.pid, agent))
        .collect::<HashMap<_, _>>();

    let mut working_pids = working.keys().copied().collect::<Vec<_>>();
    working_pids.sort_unstable();

    let active = working_pids
        .into_iter()
        .filter_map(|pid| {
            let agent = agent_by_pid.get(&pid)?;
            let location = if agent.project.is_empty() {
                "unknown".to_string()
            } else {
                format_project_location(&agent.project, &agent.branch)
            };
            Some(json!({
                "pid": pid,
                "age_secs": working.get(&pid).copied().unwrap_or(0),
                "cpu": get_process_cpu(pid),
                "location": location,
                "kind": agent.kind.as_str(),
                "attention": attention.contains_key(&pid),
            }))
        })
        .collect::<Vec<_>>();

    let inactive = agent_processes
        .into_iter()
        .filter(|process| !working.contains_key(&process.pid))
        .filter_map(|process| {
            let agent = agent_by_pid.get(&process.pid)?;
            let location = if agent.project.is_empty() {
                "unknown".to_string()
            } else {
                format_project_location(&agent.project, &agent.branch)
            };
            Some(json!({
                "pid": process.pid,
                "location": location,
                "kind": agent.kind.as_str(),
                "attention": attention.contains_key(&process.pid),
            }))
        })
        .collect::<Vec<_>>();

    let sleep_disabled = is_sleep_disabled();
    let app_settings = settings::AppSettings::load();
    let prevention = &app_settings.sleep_prevention;
    let profiles = profile_summaries(&dirs::home_dir().unwrap_or_default(), &agents);
    let payload = json!({
        "agents": agents,
        "profiles": profiles,
        "active": active,
        "inactive": inactive,
        "sleep_disabled": sleep_disabled,
        "manual_enabled": prevention.enabled,
        "force": prevention.force.as_str(),
        "sleep_by": prevention.sleep_by,
        "bedtime": prevention.bedtime,
        "low_battery_sleep": prevention.low_battery_sleep,
        "low_battery": on_low_battery(prevention.low_battery_sleep),
        "auto_resume": app_settings.auto_resume.enabled,
        "menu_icon": !app_settings.hide_menu_icon,
        "thermal_warning": check_thermal_warning(),
    });
    println!("{}", payload);
    Ok(())
}

fn get_file_age(path: &PathBuf) -> Option<u64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .elapsed()
        .ok()
        .map(|d| d.as_secs())
}

fn get_process_cpu(pid: u32) -> f32 {
    process_cpu_percent(pid).unwrap_or(0.0)
}

fn is_process_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

fn is_lid_closed() -> bool {
    unsafe {
        let service_name = b"IOPMrootDomain\0";
        let matching = IOServiceMatching(service_name.as_ptr() as *const i8);
        if matching.is_null() {
            return false;
        }

        let root_domain = IOServiceGetMatchingService(kIOMasterPortDefault, matching);
        if root_domain == MACH_PORT_NULL {
            return false;
        }

        let key = CFString::new("AppleClamshellState");
        let property = IORegistryEntryCreateCFProperty(
            root_domain,
            key.as_concrete_TypeRef(),
            kCFAllocatorDefault,
            0,
        );

        IOObjectRelease(root_domain);

        if property.is_null() {
            return false;
        }

        CFBoolean::wrap_under_create_rule(property as _).into()
    }
}

fn force_sleep_now() {
    let _ = Command::new("sudo").args(["pmset", "sleepnow"]).output();
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(state_id: i32, event_type: u32) -> f64;
}

/// Input this recent means someone is at the Mac, whatever the lid says.
const RECENT_INPUT_SECS: f64 = 60.0;

/// Seconds since the last keyboard, mouse or trackpad event from any device.
fn seconds_since_last_user_input() -> f64 {
    const HID_SYSTEM_STATE: i32 = 1; // kCGEventSourceStateHIDSystemState
    const ANY_INPUT_EVENT: u32 = u32::MAX; // kCGAnyInputEventType
    unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, ANY_INPUT_EVENT) }
}

fn has_active_external_display() -> bool {
    core_graphics::display::CGDisplay::active_displays().map_or(true, |displays| {
        displays
            .into_iter()
            .any(|id| !core_graphics::display::CGDisplay::new(id).is_builtin())
    })
}

/// A docked MacBook (lid closed, external display, keyboard and mouse) also
/// reports a closed lid: only a closed lid with no external display and no
/// recent input means the user walked away.
fn is_lid_closed_and_unattended() -> bool {
    is_lid_closed()
        && !has_active_external_display()
        && seconds_since_last_user_input() >= RECENT_INPUT_SECS
}

fn enable_sleep_and_trigger_if_lid_closed() -> Result<()> {
    set_sleep_disabled(false)?;
    if is_lid_closed_and_unattended() {
        logging::log("[lid] Lid closed and Mac unattended, sleeping now");
        force_sleep_now();
    }
    Ok(())
}

/// The "Pop" at lid close says "asp keeps this Mac awake". It plays only when
/// sleep is really disabled: a working agent alone isn't enough, since low
/// battery, force sleep or a thermal warning let the Mac sleep anyway (the Pop
/// played at 7 % battery and the Mac slept right after, 02/12/2026).
fn on_lid_closed() {
    if is_sleep_disabled() {
        logging::log("[lid] Lid closed, the Mac stays awake");
        play_lid_close_sound();
    }
}

fn play_lid_close_sound() {
    std::thread::spawn(|| {
        let current_vol = Command::new("osascript")
            .args(["-e", "output volume of (get volume settings)"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(50);

        let _ = Command::new("osascript")
            .args(["-e", "set volume output volume 100"])
            .output();

        let _ = Command::new("afplay")
            .args(["/System/Library/Sounds/Pop.aiff"])
            .output();

        let _ = Command::new("osascript")
            .args(["-e", &format!("set volume output volume {}", current_vol)])
            .output();
    });
}

unsafe extern "C" fn clamshell_notification_callback(
    _refcon: *mut std::ffi::c_void,
    _service: io_service_t,
    _message_type: u32,
    _message_argument: *mut std::ffi::c_void,
) {
    let lid_closed = is_lid_closed();
    let was_closed = LID_WAS_CLOSED.swap(lid_closed, Ordering::SeqCst);

    if lid_closed && !was_closed {
        LID_JUST_CLOSED.store(true, Ordering::SeqCst);
    }
}

fn start_clamshell_notifications() {
    std::thread::spawn(|| unsafe {
        let notify_port = IONotificationPortCreate(kIOMasterPortDefault);
        if notify_port.is_null() {
            eprintln!("Failed to create IONotificationPort");
            return;
        }

        let run_loop_source = IONotificationPortGetRunLoopSource(notify_port);
        if run_loop_source.is_null() {
            eprintln!("Failed to get run loop source");
            IONotificationPortDestroy(notify_port);
            return;
        }

        CFRunLoopAddSource(
            CFRunLoopGetCurrent(),
            run_loop_source as *mut _,
            kCFRunLoopDefaultMode,
        );

        let service_name = b"IOPMrootDomain\0";
        let matching = IOServiceMatching(service_name.as_ptr() as *const i8);
        if matching.is_null() {
            eprintln!("Failed to create matching dictionary");
            IONotificationPortDestroy(notify_port);
            return;
        }

        let root_domain = IOServiceGetMatchingService(kIOMasterPortDefault, matching);
        if root_domain == MACH_PORT_NULL {
            eprintln!("Failed to find IOPMrootDomain");
            IONotificationPortDestroy(notify_port);
            return;
        }

        let interest_type = b"IOGeneralInterest\0";
        let mut notification: io_object_t = 0;

        let result = IOServiceAddInterestNotification(
            notify_port,
            root_domain,
            interest_type.as_ptr() as *const i8,
            clamshell_notification_callback,
            ptr::null_mut(),
            &mut notification,
        );

        IOObjectRelease(root_domain);

        if result != 0 {
            eprintln!("Failed to add interest notification: {}", result);
            IONotificationPortDestroy(notify_port);
            return;
        }

        CFRunLoopRun();
    });
}

fn cmd_cleanup() -> Result<()> {
    cleanup_stale_pids();
    sync_sleep_state("cleanup", sleep_prevention_enabled_from_settings())
}

fn cmd_force(mode: Option<String>, within: Option<String>) -> Result<()> {
    logging::init_quiet();
    let mut app_settings = settings::AppSettings::load();

    let new_mode = match mode.as_deref() {
        None => {
            println!("{}", describe_sleep_override(&app_settings.sleep_prevention));
            return Ok(());
        }
        Some("awake") => settings::SleepOverride::ForceAwake,
        Some("sleep") => settings::SleepOverride::ForceSleep,
        Some("auto") => settings::SleepOverride::Auto,
        Some("when-done") => settings::SleepOverride::SleepWhenDone,
        Some(other) => anyhow::bail!(
            "Invalid mode '{}': use awake, sleep, when-done, or auto",
            other
        ),
    };
    let sleep_by = match within.as_deref() {
        None => None,
        Some(_) if new_mode != settings::SleepOverride::SleepWhenDone => {
            anyhow::bail!("--within only applies to when-done")
        }
        Some(text) => {
            let minutes = parse_duration_minutes(text).ok_or_else(|| {
                anyhow::anyhow!("Invalid duration '{}': use e.g. 30m, 1h, 1h30", text)
            })?;
            Some(unix_now() + minutes * 60)
        }
    };

    app_settings.sleep_prevention.force = new_mode;
    app_settings.sleep_prevention.sleep_by = sleep_by;
    // Whoever runs this is at the Mac.
    app_settings.sleep_prevention.sleep_until_user_returns = false;
    app_settings.save().map_err(anyhow::Error::msg)?;
    logging::log(&format!(
        "[force] mode set to {}{}",
        new_mode.as_str(),
        sleep_by.map_or(String::new(), |_| " with a time limit".to_string())
    ));

    sync_sleep_state_impl("force", app_settings.sleep_prevention.enabled, true)?;
    println!("{}", describe_sleep_override(&app_settings.sleep_prevention));
    Ok(())
}

fn describe_sleep_override(prevention: &settings::SleepPreventionSettings) -> String {
    match prevention.sleep_by {
        Some(sleep_by) if prevention.force == settings::SleepOverride::SleepWhenDone => format!(
            "force: when-done, at the latest in {} min",
            sleep_by.saturating_sub(unix_now()).div_ceil(60)
        ),
        _ => format!("force: {}", prevention.force.as_str()),
    }
}

fn cmd_bedtime(time: Option<String>) -> Result<()> {
    logging::init_quiet();
    let mut app_settings = settings::AppSettings::load();
    let bedtime = match time.as_deref() {
        None => {
            println!(
                "bedtime: {}",
                app_settings.sleep_prevention.bedtime.as_deref().unwrap_or("off")
            );
            return Ok(());
        }
        Some("off") => None,
        Some(text) => Some(format_clock_time(parse_clock_time(text).ok_or_else(|| {
            anyhow::anyhow!("Invalid time '{}': use e.g. 23:30, 2h, 1am", text)
        })?)),
    };
    app_settings.sleep_prevention.bedtime = bedtime.clone();
    // Only bedtimes from now on count: setting 2:00 in the afternoon must
    // not put the Mac to sleep right away.
    app_settings.sleep_prevention.bedtime_done_at = bedtime.as_ref().map(|_| unix_now());
    app_settings.save().map_err(anyhow::Error::msg)?;
    let described = bedtime.as_deref().unwrap_or("off");
    logging::log(&format!("[bedtime] set to {}", described));
    println!("bedtime: {}", described);
    Ok(())
}

fn cmd_low_battery(percent: Option<String>) -> Result<()> {
    logging::init_quiet();
    let mut app_settings = settings::AppSettings::load();
    let describe = |threshold: Option<u8>| {
        threshold.map_or("off".to_string(), |percent| format!("{}%", percent))
    };
    let threshold = match percent.as_deref() {
        None => {
            println!(
                "low battery sleep: {}",
                describe(app_settings.sleep_prevention.low_battery_sleep)
            );
            return Ok(());
        }
        Some("off") => None,
        Some(text) => {
            let percent = text
                .trim()
                .trim_end_matches('%')
                .parse::<u8>()
                .ok()
                .filter(|percent| (1..=99).contains(percent))
                .ok_or_else(|| anyhow::anyhow!("Invalid charge '{}': use 1 to 99, or off", text))?;
            Some(percent)
        }
    };
    app_settings.sleep_prevention.low_battery_sleep = threshold;
    app_settings.save().map_err(anyhow::Error::msg)?;
    logging::log(&format!("[battery] low battery sleep set to {}", describe(threshold)));
    sync_sleep_state_impl("low-battery", app_settings.sleep_prevention.enabled, true)?;
    println!("low battery sleep: {}", describe(threshold));
    Ok(())
}

/// Thermal recovery: clear the working markers and re-enable sleep, but keep
/// force_awake — thermal is a temporary override that sync_sleep_state
/// already suppresses; force resumes once the warning clears.
fn reset_markers_and_enable_sleep() -> Result<()> {
    let _ = fs::remove_dir_all(runtime_dir::pids_dir());
    let _ = fs::create_dir_all(runtime_dir::pids_dir());
    enable_sleep_and_trigger_if_lid_closed()
}

fn cmd_reset() -> Result<()> {
    // A user-invoked reset is an explicit "back to normal, let it sleep" —
    // drop any force override too, otherwise the next sync would immediately
    // re-apply it.
    let mut app_settings = settings::AppSettings::load();
    let prevention = &app_settings.sleep_prevention;
    if prevention.force != settings::SleepOverride::Auto
        || prevention.sleep_by.is_some()
        || prevention.sleep_until_user_returns
    {
        app_settings.sleep_prevention.force = settings::SleepOverride::Auto;
        app_settings.sleep_prevention.sleep_by = None;
        app_settings.sleep_prevention.sleep_until_user_returns = false;
        let _ = app_settings.save();
        logging::log("[reset] force override cleared");
    }
    reset_markers_and_enable_sleep()?;
    println!("Reset complete. Sleep re-enabled.");
    Ok(())
}

fn cmd_thermal() -> Result<()> {
    let warning = check_thermal_warning();
    if warning {
        println!("THERMAL WARNING DETECTED!");
        // Force reset if thermal warning (keeps the force_awake toggle)
        reset_markers_and_enable_sleep()?;
    } else {
        println!("Thermal state: OK");
    }
    Ok(())
}

fn cmd_daemon(interval: u64) -> Result<()> {
    eprintln!(
        "Daemon started (interval: {}s, thermal check: 30s)",
        interval
    );

    let mut thermal_counter = 0u64;

    loop {
        // Cleanup every interval
        let _ = cmd_cleanup();

        // Thermal check every 30 seconds
        thermal_counter += interval;
        if thermal_counter >= 30 {
            thermal_counter = 0;
            if check_thermal_warning() {
                eprintln!("Thermal warning! Forcing sleep re-enable.");
                let _ = reset_markers_and_enable_sleep();
            }
        }

        std::thread::sleep(Duration::from_secs(interval));
    }
}

fn create_tray_title(count: usize, manual_enabled: bool) -> String {
    if manual_enabled && count > 0 {
        format!("ON {}", count)
    } else {
        "Zz".to_string()
    }
}

fn real_user_from_console() -> Option<String> {
    let output = Command::new("stat")
        .args(["-f", "%Su", "/dev/console"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let user = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!user.is_empty() && user != "root").then_some(user)
}

/// The human the install/uninstall is for, even when running elevated.
/// First-time setup runs `asp install` through osascript "with administrator
/// privileges", as root WITHOUT SUDO_USER set; there the console user is the
/// real user.
fn resolve_real_user() -> Option<String> {
    if let Ok(sudo_user) = std::env::var("SUDO_USER") {
        let sudo_user = sudo_user.trim();
        if !sudo_user.is_empty() && sudo_user != "root" {
            return Some(sudo_user.to_string());
        }
    }
    if unsafe { libc::geteuid() } == 0 {
        return real_user_from_console();
    }
    None
}

fn resolve_user_home() -> Result<PathBuf> {
    if let Some(user) = resolve_real_user() {
        let user_record = format!("/Users/{}", user);
        if let Ok(output) = Command::new("dscl")
            .args([".", "-read", &user_record, "NFSHomeDirectory"])
            .output()
        {
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                for line in stdout.lines() {
                    if let Some(home) = line.trim().strip_prefix("NFSHomeDirectory:") {
                        let home = home.trim();
                        if !home.is_empty() {
                            return Ok(PathBuf::from(home));
                        }
                    }
                }
            }
        }
        return Ok(PathBuf::from(user_record));
    }

    dirs::home_dir().context("Could not find home directory")
}

#[cfg(unix)]
fn fix_user_ownership(path: &Path) {
    let Some(user) = resolve_real_user() else {
        return;
    };
    let Some(path) = path.to_str() else {
        return;
    };
    let _ = Command::new("chown").args(["-R", &user, path]).status();
}

fn hook_value_contains_owned_command(value: &serde_json::Value) -> bool {
    hook_value_contains_marker(value, &OWNED_HOOK_MARKERS)
}

/// Every marker identifying ASP-owned hook entries in Claude settings files.
fn claude_owned_markers() -> Vec<&'static str> {
    CLAUDE_HOOK_MARKERS
        .iter()
        .chain(OWNED_HOOK_MARKERS.iter())
        .copied()
        .collect()
}

fn claude_hook_group(script: &Path) -> serde_json::Value {
    json!({
        "hooks": [
            {
                "type": "command",
                "command": script.display().to_string()
            }
        ]
    })
}

/// Merge ASP's hooks into ~/.claude/settings.json, preserving any hooks the
/// user configured themselves: prune ASP-owned groups by marker, then append
/// fresh ones per event.
fn install_claude_hooks(settings_file: &Path, hooks_dir: &Path) -> Result<()> {
    let mut json = if settings_file.exists() {
        let content = fs::read_to_string(settings_file)
            .with_context(|| format!("Failed to read {}", settings_file.display()))?;
        serde_json::from_str::<serde_json::Value>(&content)
            .with_context(|| format!("Failed to parse {}", settings_file.display()))?
    } else {
        json!({})
    };

    if !json.is_object() {
        json = json!({});
    }
    if !json
        .get("hooks")
        .map(serde_json::Value::is_object)
        .unwrap_or(false)
    {
        json["hooks"] = json!({});
    }

    let hooks = json
        .get_mut("hooks")
        .expect("hooks object was just ensured");
    remove_owned_hook_groups(hooks, &claude_owned_markers());
    prune_empty_hook_events(hooks);

    let prevent_path = hooks_dir.join("prevent-sleep.sh");
    let refresh_path = hooks_dir.join("refresh-sleep.sh");
    let allow_path = hooks_dir.join("allow-sleep.sh");
    let attention_path = hooks_dir.join("agent-attention.sh");
    let interrupted_path = hooks_dir.join("agent-interrupted.sh");

    let hooks = hooks
        .as_object_mut()
        .context("Failed to prepare Claude hooks object")?;
    append_hook_group(hooks, "UserPromptSubmit", claude_hook_group(&prevent_path));
    for event in CLAUDE_REFRESH_EVENTS {
        append_hook_group(hooks, event, claude_hook_group(&refresh_path));
    }
    append_hook_group(hooks, "Notification", claude_hook_group(&attention_path));
    append_hook_group(hooks, "Stop", claude_hook_group(&allow_path));
    append_hook_group(hooks, "StopFailure", claude_hook_group(&interrupted_path));

    fs::create_dir_all(settings_file.parent().unwrap())?;
    fs::write(settings_file, serde_json::to_string_pretty(&json)?)
        .with_context(|| format!("Failed to write {}", settings_file.display()))?;
    println!("  Updated {}", settings_file.display());

    Ok(())
}

/// Up to date: the latest events ASP hooks (SubagentStop, then StopFailure
/// for auto-resume) are there.
fn claude_settings_have_asp_hooks(settings_file: &Path) -> bool {
    let Some(hooks) = fs::read_to_string(settings_file)
        .ok()
        .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
        .and_then(|json| json.get("hooks").cloned())
    else {
        return false;
    };
    let has = |event: &str, marker: &str| {
        hooks
            .get(event)
            .is_some_and(|groups| hook_value_contains_marker(groups, &[marker]))
    };
    has("SubagentStop", ".claude/hooks/refresh-sleep.sh")
        && has("StopFailure", ".claude/hooks/agent-interrupted.sh")
}

/// Any ASP hook at all: the user installed ASP for this profile.
fn claude_settings_mention_asp(settings_file: &Path) -> bool {
    fs::read_to_string(settings_file)
        .ok()
        .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
        .and_then(|json| json.get("hooks").cloned())
        .is_some_and(|hooks| hook_value_contains_marker(&hooks, &CLAUDE_HOOK_MARKERS))
}

/// StopFailure → `asp interrupted`, forwarding the hook JSON (error type and
/// message) from stdin.
fn write_interrupted_hook_script(hooks_dir: &Path) -> std::io::Result<()> {
    let path = hooks_dir.join("agent-interrupted.sh");
    fs::write(
        &path,
        format!(
            "#!/bin/bash\n[ -x \"{}\" ] && cat | \"{}\" interrupted 2>/dev/null || true\n",
            APP_BINARY_PATH, APP_BINARY_PATH
        ),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Sessions started with another CLAUDE_CONFIG_DIR read that profile's
/// settings.json, so without this they never report working and the Mac
/// sleeps under them. Returns the settings files that were updated.
fn install_claude_profile_hooks(home: &Path) -> Vec<PathBuf> {
    let hooks_dir = home.join(".claude").join("hooks");
    if !hooks_dir.join("prevent-sleep.sh").exists() {
        return Vec::new();
    }
    // Upgrades from versions without auto-resume get its hook script here,
    // with no setup prompt.
    if !hooks_dir.join("agent-interrupted.sh").exists() {
        if let Err(e) = write_interrupted_hook_script(&hooks_dir) {
            logging::log(&format!("[hooks] Could not write agent-interrupted.sh: {}", e));
        }
    }
    let mut updated = Vec::new();
    for (index, dir) in claude_config_dirs(home).into_iter().enumerate() {
        let settings_file = dir.join("settings.json");
        if claude_settings_have_asp_hooks(&settings_file) {
            continue;
        }
        // ~/.claude itself is set up by `asp install`; here it only gets
        // the newer events added, never hooks the user removed.
        if index == 0 && !claude_settings_mention_asp(&settings_file) {
            continue;
        }
        match install_claude_hooks(&settings_file, &hooks_dir) {
            Ok(()) => updated.push(settings_file),
            Err(e) => logging::log(&format!(
                "[hooks] Could not add hooks to {}: {}",
                settings_file.display(),
                e
            )),
        }
    }
    updated
}

/// Remove ASP-owned hooks from one Claude settings file, keeping the user's.
fn remove_claude_hooks(settings_file: &Path) -> bool {
    let Ok(content) = fs::read_to_string(settings_file) else {
        return false;
    };
    let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&content) else {
        return false;
    };
    let Some(hooks) = json.get_mut("hooks") else {
        return false;
    };
    if !remove_owned_hook_groups(hooks, &claude_owned_markers()) {
        return false;
    }
    prune_empty_hook_events(hooks);
    let hooks_empty = hooks.as_object().map(|events| events.is_empty()).unwrap_or(false);
    if hooks_empty {
        if let Some(settings) = json.as_object_mut() {
            settings.remove("hooks");
        }
    }
    let Ok(serialized) = serde_json::to_string_pretty(&json) else {
        return false;
    };
    fs::write(settings_file, serialized).is_ok()
}

fn install_codex_hooks(home: &Path, app_binary: &str) -> Result<()> {
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir)
        .with_context(|| format!("Failed to create {}", codex_dir.display()))?;

    let config_file = codex_dir.join("config.toml");
    enable_codex_hooks_feature(&config_file)?;

    let hooks_file = codex_dir.join("hooks.json");
    let mut hooks_json = if hooks_file.exists() {
        let content = fs::read_to_string(&hooks_file)
            .with_context(|| format!("Failed to read {}", hooks_file.display()))?;
        serde_json::from_str::<serde_json::Value>(&content)
            .with_context(|| format!("Failed to parse {}", hooks_file.display()))?
    } else {
        json!({})
    };

    if !hooks_json.is_object() {
        hooks_json = json!({});
    }
    if !hooks_json
        .get("hooks")
        .map(serde_json::Value::is_object)
        .unwrap_or(false)
    {
        hooks_json["hooks"] = json!({});
    }

    // The Telegram listening hook is ASP's too, but only there for those
    // who use it: kept, at the same place (Codex trusts it by position).
    let telegram_hook = hooks_json["hooks"]["Stop"]
        .as_array()
        .is_some_and(|groups| groups.iter().any(telegram::is_codex_hook_group));
    if let Some(hooks) = hooks_json.get_mut("hooks") {
        remove_owned_hook_groups(hooks, &OWNED_HOOK_MARKERS);
        prune_empty_hook_events(hooks);
    }

    let start_command =
        format!("[ -x \"{app_binary}\" ] && \"{app_binary}\" start 2>/dev/null || true");
    let refresh_command =
        format!("[ -x \"{app_binary}\" ] && \"{app_binary}\" refresh 2>/dev/null || true");
    let stop_command =
        format!("[ -x \"{app_binary}\" ] && \"{app_binary}\" stop 2>/dev/null || true");

    let hooks = hooks_json
        .get_mut("hooks")
        .and_then(serde_json::Value::as_object_mut)
        .context("Failed to prepare Codex hooks object")?;
    append_hook_group(
        hooks,
        "UserPromptSubmit",
        command_hook_group(&start_command, None),
    );
    append_hook_group(
        hooks,
        "PreToolUse",
        command_hook_group(&refresh_command, Some("*")),
    );
    append_hook_group(
        hooks,
        "PostToolUse",
        command_hook_group(&refresh_command, Some("*")),
    );
    append_hook_group(hooks, "Stop", command_hook_group(&stop_command, None));
    if telegram_hook {
        append_hook_group(hooks, "Stop", telegram::codex_hook_group(Path::new(app_binary)));
    }

    fs::write(&hooks_file, serde_json::to_string_pretty(&hooks_json)?)
        .with_context(|| format!("Failed to write {}", hooks_file.display()))?;

    #[cfg(unix)]
    fix_user_ownership(&codex_dir);

    println!("  Updated {}", config_file.display());
    println!("  Updated {}", hooks_file.display());

    Ok(())
}

const HERMES_HOOK_EVENTS: [&str; 7] = [
    "pre_llm_call",
    "post_llm_call",
    "pre_tool_call",
    "post_tool_call",
    "on_session_end",
    "on_session_finalize",
    "on_session_reset",
];

fn hermes_hooks_yaml(script_path: &str) -> String {
    let mut yaml = String::from("hooks:\n");
    for event in HERMES_HOOK_EVENTS {
        yaml.push_str(&format!(
            "  {event}:\n    - command: \"{script_path}\"\n      timeout: 5\n"
        ));
    }
    yaml
}

fn is_top_level_yaml_line(line: &str) -> bool {
    !line.trim().is_empty()
        && !line.trim_start().starts_with('#')
        && line.chars().next().is_some_and(|ch| !ch.is_whitespace())
}

fn yaml_value_before_comment(value: &str) -> &str {
    value.split('#').next().unwrap_or(value).trim()
}

fn root_hooks_line_value(line: &str) -> Option<&str> {
    if !is_top_level_yaml_line(line) {
        return None;
    }
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("hooks")?.trim_start();
    let value = rest.strip_prefix(':')?.trim_start();
    Some(value)
}

fn hermes_event_line(line: &str) -> Option<(&'static str, bool, bool)> {
    let trimmed = line.trim();
    HERMES_HOOK_EVENTS.iter().copied().find_map(|event| {
        let rest = trimmed.strip_prefix(event)?.trim_start();
        let value = rest.strip_prefix(':')?.trim_start();
        let value_before_comment = yaml_value_before_comment(value);
        let can_append_entry = value_before_comment.is_empty() || value_before_comment == "[]";
        let normalize_empty_list = value_before_comment == "[]";
        Some((event, can_append_entry, normalize_empty_list))
    })
}

fn hermes_hook_entry_yaml(script_path: &str) -> [String; 2] {
    [
        format!("    - command: \"{script_path}\""),
        "      timeout: 5".to_string(),
    ]
}

fn set_hermes_hooks_config(content: &str, script_path: &str) -> String {
    if content.contains(script_path) {
        return content.to_string();
    }

    let block = hermes_hooks_yaml(script_path);
    if content.trim().is_empty() {
        return block;
    }

    let lines = content.lines().collect::<Vec<_>>();
    if let Some(hooks_idx) = lines
        .iter()
        .position(|line| root_hooks_line_value(line).is_some())
    {
        let hooks_value = root_hooks_line_value(lines[hooks_idx]).unwrap_or_default();
        let hooks_value_before_comment = yaml_value_before_comment(hooks_value);
        let normalize_empty_hooks_map = hooks_value_before_comment == "{}";
        let hooks_end = lines[hooks_idx + 1..]
            .iter()
            .position(|line| is_top_level_yaml_line(line))
            .map(|offset| hooks_idx + 1 + offset)
            .unwrap_or(lines.len());
        let mut seen_events = HashSet::new();
        let mut output = Vec::new();

        output.extend(lines[..hooks_idx].iter().map(|line| (*line).to_string()));
        if normalize_empty_hooks_map {
            output.push("hooks:".to_string());
        } else {
            output.push(lines[hooks_idx].to_string());
        }

        for line in &lines[hooks_idx + 1..hooks_end] {
            if normalize_empty_hooks_map {
                output.push((*line).to_string());
                continue;
            }
            if let Some((event, can_append_entry, normalize_empty_list)) = hermes_event_line(line) {
                seen_events.insert(event);
                if normalize_empty_list {
                    output.push(format!("  {event}:"));
                } else {
                    output.push((*line).to_string());
                }
                if can_append_entry {
                    for entry_line in hermes_hook_entry_yaml(script_path) {
                        output.push(entry_line);
                    }
                }
            } else {
                output.push((*line).to_string());
            }
        }

        for event in HERMES_HOOK_EVENTS {
            if seen_events.insert(event) {
                output.push(format!("  {event}:"));
                for entry_line in hermes_hook_entry_yaml(script_path) {
                    output.push(entry_line);
                }
            }
        }

        output.extend(lines[hooks_end..].iter().map(|line| (*line).to_string()));
        return format!("{}\n", output.join("\n"));
    }

    let separator = if content.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    format!("{content}{separator}{block}")
}

fn remove_hermes_hooks_config(content: &str, script_path: &str) -> String {
    let command_line = format!("command: \"{script_path}\"");
    let mut output = Vec::new();
    let mut lines = content.lines().peekable();

    while let Some(line) = lines.next() {
        if line.trim_start().starts_with('-') && line.contains(&command_line) {
            if lines
                .peek()
                .is_some_and(|next| next.trim_start().starts_with("timeout:"))
            {
                lines.next();
            }
            continue;
        }
        output.push(line.to_string());
    }

    if content.ends_with('\n') {
        format!("{}\n", output.join("\n"))
    } else {
        output.join("\n")
    }
}

fn hermes_hook_script(app_binary: &str) -> String {
    format!(
        r#"#!/bin/bash
set -euo pipefail
ASP="{app_binary}"
[ -x "$ASP" ] || ASP="/usr/local/bin/asp"
[ -x "$ASP" ] || exit 0

payload="$(cat 2>/dev/null || true)"
event="${{HERMES_HOOK_EVENT:-${{hook_event_name:-}}}}"
if [ -z "$event" ]; then
  event="$(printf '%s' "$payload" | /usr/bin/sed -n 's/.*"hook_event_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | /usr/bin/head -n 1)"
fi
if [ -z "$event" ]; then
  event="$(printf '%s' "$payload" | /usr/bin/sed -n 's/.*"event"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | /usr/bin/head -n 1)"
fi

find_hermes_pid() {{
  local pid="${{PPID:-}}"
  local depth=0
  while [ -n "$pid" ] && [ "$pid" != "0" ] && [ "$depth" -lt 30 ]; do
    local line
    line="$(/bin/ps -p "$pid" -o pid=,comm=,args= 2>/dev/null || true)"
    case "$line" in
      *hermes*|*hermes_cli.main*) printf '%s\n' "$pid"; return 0 ;;
    esac
    pid="$(/bin/ps -p "$pid" -o ppid= 2>/dev/null | /usr/bin/tr -d ' ' || true)"
    depth=$((depth + 1))
  done
  return 1
}}

agent_pid="${{HERMES_ASP_AGENT_PID:-}}"
[ -n "$agent_pid" ] || agent_pid="$(find_hermes_pid || true)"
[ -n "$agent_pid" ] || exit 0
state_dir="${{TMPDIR:-/tmp}}/agents-sleep-preventer-hermes"
/bin/mkdir -p "$state_dir"
heartbeat_pid_file="$state_dir/$agent_pid.pid"
stop_file="$state_dir/$agent_pid.stop"

start_heartbeat() {{
  /bin/rm -f "$stop_file"
  if [ -f "$heartbeat_pid_file" ] && /bin/kill -0 "$(cat "$heartbeat_pid_file")" 2>/dev/null; then
    return 0
  fi
  (
    while /bin/kill -0 "$agent_pid" 2>/dev/null && [ ! -f "$stop_file" ]; do
      "$ASP" start --pid "$agent_pid" 2>/dev/null || true
      /bin/sleep 10
    done
  ) >/dev/null 2>&1 &
  printf '%s\n' "$!" > "$heartbeat_pid_file"
}}

stop_heartbeat() {{
  /usr/bin/touch "$stop_file"
  if [ -f "$heartbeat_pid_file" ]; then
    /bin/kill "$(cat "$heartbeat_pid_file")" 2>/dev/null || true
    /bin/rm -f "$heartbeat_pid_file"
  fi
  "$ASP" stop --pid "$agent_pid" 2>/dev/null || true
}}

case "$event" in
  on_session_end|on_session_finalize|on_session_reset|agent:end|subagent_stop) stop_heartbeat ;;
  *) "$ASP" start --pid "$agent_pid" 2>/dev/null || true; start_heartbeat ;;
esac
"#
    )
}

fn hermes_config_paths(home: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let default_config = home.join(".hermes/config.yaml");
    if default_config.exists() {
        paths.push(default_config);
    }

    let profiles_dir = home.join(".hermes/profiles");
    if let Ok(entries) = fs::read_dir(profiles_dir) {
        for entry in entries.flatten() {
            let config = entry.path().join("config.yaml");
            if config.exists() {
                paths.push(config);
            }
        }
    }

    paths
}

fn install_hermes_hooks(home: &Path, app_binary: &str) -> Result<usize> {
    let config_paths = hermes_config_paths(home);
    let mut updated = 0;

    for config_path in config_paths {
        let Some(config_dir) = config_path.parent() else {
            continue;
        };
        let hooks_dir = config_dir.join("agent-hooks");
        fs::create_dir_all(&hooks_dir)
            .with_context(|| format!("Failed to create {}", hooks_dir.display()))?;
        let script_path = hooks_dir.join("asp-sleep.sh");
        fs::write(&script_path, hermes_hook_script(app_binary))
            .with_context(|| format!("Failed to write {}", script_path.display()))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))?;
            fix_user_ownership(&hooks_dir);
        }

        let content = fs::read_to_string(&config_path).unwrap_or_default();
        let updated_content = set_hermes_hooks_config(&content, &script_path.to_string_lossy());
        if updated_content != content {
            fs::write(&config_path, updated_content)
                .with_context(|| format!("Failed to write {}", config_path.display()))?;
        }
        updated += 1;
        println!("  Updated {}", config_path.display());
    }

    Ok(updated)
}

fn remove_hermes_hooks(home: &Path) -> Result<usize> {
    let mut removed = 0;
    for config_path in hermes_config_paths(home) {
        if let Some(config_dir) = config_path.parent() {
            let script_path = config_dir.join("agent-hooks/asp-sleep.sh");
            let script_path_text = script_path.to_string_lossy();
            let content = fs::read_to_string(&config_path).unwrap_or_default();
            let updated_content = remove_hermes_hooks_config(&content, &script_path_text);
            if updated_content != content {
                fs::write(&config_path, updated_content)
                    .with_context(|| format!("Failed to write {}", config_path.display()))?;
            }
            let _ = fs::remove_file(script_path);
            removed += 1;
        }
    }
    Ok(removed)
}

fn remove_codex_hooks(home: &Path) -> Result<bool> {
    let hooks_file = home.join(".codex/hooks.json");
    if !hooks_file.exists() {
        return Ok(false);
    }

    let content = fs::read_to_string(&hooks_file)
        .with_context(|| format!("Failed to read {}", hooks_file.display()))?;
    let Ok(mut hooks_json) = serde_json::from_str::<serde_json::Value>(&content) else {
        eprintln!(
            "Warning: could not parse {}, leaving it unchanged",
            hooks_file.display()
        );
        return Ok(false);
    };

    let changed = hooks_json
        .get_mut("hooks")
        .map(|hooks| remove_owned_hook_groups(hooks, &OWNED_HOOK_MARKERS))
        .unwrap_or(false);
    if !changed {
        return Ok(false);
    }

    if let Some(hooks) = hooks_json.get_mut("hooks") {
        prune_empty_hook_events(hooks);
    }

    if let Some(root) = hooks_json.as_object_mut() {
        let hooks_empty = root
            .get("hooks")
            .and_then(serde_json::Value::as_object)
            .map(|hooks| hooks.is_empty())
            .unwrap_or(false);
        if hooks_empty {
            root.remove("hooks");
        }
        if root.is_empty() {
            fs::remove_file(&hooks_file)
                .with_context(|| format!("Failed to remove {}", hooks_file.display()))?;
            return Ok(true);
        }
    }

    fs::write(&hooks_file, serde_json::to_string_pretty(&hooks_json)?)
        .with_context(|| format!("Failed to write {}", hooks_file.display()))?;

    Ok(true)
}

fn is_codex_hooks_installed(home: &Path) -> bool {
    let hooks_file = home.join(".codex/hooks.json");
    let Ok(content) = fs::read_to_string(hooks_file) else {
        return false; // missing file: setup can create it
    };
    let Ok(hooks_json) = serde_json::from_str::<serde_json::Value>(&content) else {
        // Unparseable hooks.json: install would fail on the same parse, so
        // gating here would make every launch prompt-and-exit. Fail open.
        return true;
    };
    hook_value_contains_owned_command(&hooks_json)
}

fn is_claude_hooks_installed(home: &Path) -> bool {
    // agent-attention.sh checked too so upgrades from pre-notification
    // versions re-run setup and pick up the Notification hook.
    if !home.join(".claude/hooks/prevent-sleep.sh").exists()
        || !home.join(".claude/hooks/agent-attention.sh").exists()
    {
        return false;
    }

    // The SubagentStop keep-awake hook is required so upgrades from
    // pre-subagent versions re-run setup and pick up the subagent +
    // PostToolUse events.
    let Ok(content) = fs::read_to_string(home.join(".claude/settings.json")) else {
        return false; // missing file: setup can create it
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) else {
        // Unparseable settings.json: install would fail on the same parse
        // error, so gating here would make every launch prompt-and-exit.
        // Run with the existing (script-based) hooks instead.
        return true;
    };
    json.get("hooks")
        .and_then(|hooks| hooks.get("SubagentStop"))
        .map(|groups| hook_value_contains_marker(groups, &[".claude/hooks/refresh-sleep.sh"]))
        .unwrap_or(false)
}

fn is_installed() -> bool {
    let home = resolve_user_home().unwrap_or_default();
    is_claude_hooks_installed(&home) && is_codex_hooks_installed(&home)
}

fn run_first_time_setup() -> Result<()> {
    let message = "Agent Session Pilot needs to be configured for supported coding agents.

This will:
• Install the CLI tool
• Configure coding agent hooks
• Set up automatic startup

Administrator password required.";

    if !native_dialogs::show_confirm_dialog(message, "Agent Session Pilot", "Set Up", "Cancel") {
        return Ok(());
    }

    let script = "/Applications/AgentsSleepPreventer.app/Contents/MacOS/asp install -y";

    match authorization::execute_script_with_privileges(script) {
        Ok(true) => {
            native_dialogs::show_dialog(
                "Setup complete!\n\nRestart your coding agents to activate sleep prevention.",
                "Agent Session Pilot",
            );
            relaunch_app_after_install();
        }
        Ok(false) => {
            // User cancelled
        }
        Err(e) => {
            native_dialogs::show_dialog(&format!("Setup failed: {}", e), "Agent Session Pilot");
        }
    }

    Ok(())
}

/// macOS Gatekeeper "App Translocation" runs a quarantined .app from a
/// randomized read-only path whenever it's launched from outside
/// /Applications (straight off a mounted DMG, ~/Downloads, etc). TCC
/// permission grants (Accessibility, Microphone) are tied to that path,
/// so every such launch gets a fresh random path and looks like the OS
/// silently revoked previously-granted permissions. The fix is to move the
/// bundle into /Applications (a stable path) and relaunch from there.
fn ensure_running_from_applications() {
    let Some(bundle_path) = objc_utils::main_bundle_path() else {
        return;
    };
    if !bundle_path.ends_with(".app") || bundle_path == APP_BUNDLE_PATH {
        return;
    }

    logging::log(&format!(
        "[main] App running from non-standard location: {}",
        bundle_path
    ));

    let message = format!(
        "Agent Session Pilot is running from:\n{}\n\nmacOS permissions (Accessibility, Microphone) only stay granted reliably when the app runs from /Applications — otherwise they can silently reset and the dictation shortcut stops working.\n\nMove it to /Applications and relaunch now?",
        bundle_path
    );

    if !native_dialogs::show_confirm_dialog(
        &message,
        "Move to Applications?",
        "Move & Relaunch",
        "Not Now",
    ) {
        logging::log("[main] User declined moving app to /Applications");
        return;
    }

    if Path::new(APP_BUNDLE_PATH).exists() {
        let _ = fs::remove_dir_all(APP_BUNDLE_PATH);
    }

    let copied = Command::new("ditto")
        .args([bundle_path.as_str(), APP_BUNDLE_PATH])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if !copied {
        logging::log("[main] Failed to copy app to /Applications");
        native_dialogs::show_dialog(
            "Couldn't move the app automatically. Please drag AgentsSleepPreventer.app to your Applications folder yourself, then relaunch it.",
            "Move Failed",
        );
        return;
    }

    let _ = Command::new("xattr")
        .args(["-dr", "com.apple.quarantine", APP_BUNDLE_PATH])
        .status();

    logging::log("[main] Moved app to /Applications, relaunching...");
    match Command::new("open").args(["-n", APP_BUNDLE_PATH]).status() {
        Ok(status) if status.success() => std::process::exit(0),
        Ok(status) => logging::log(&format!("[main] Relaunch failed with status: {}", status)),
        Err(e) => logging::log(&format!("[main] Relaunch failed: {}", e)),
    }
}

fn relaunch_app_after_install() {
    logging::log("[main] Relaunching app after install...");
    match Command::new("open")
        .args(["-n", "/Applications/AgentsSleepPreventer.app"])
        .status()
    {
        Ok(status) if status.success() => {
            std::process::exit(0);
        }
        Ok(status) => {
            logging::log(&format!("[main] Relaunch failed with status: {}", status));
        }
        Err(e) => {
            logging::log(&format!("[main] Relaunch failed: {}", e));
        }
    }
}

fn get_process_tty(pid: u32) -> Option<String> {
    Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "tty="])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != "??")
}

fn focus_terminal_by_tty(tty: &str) {
    let tty_path = if tty.starts_with("/dev/") {
        tty.to_string()
    } else {
        format!("/dev/{}", tty)
    };

    // Try Terminal.app first
    let terminal_script = format!(
        r#"
        tell application "Terminal"
            set windowList to every window
            repeat with w in windowList
                set tabList to every tab of w
                repeat with t in tabList
                    if tty of t is "{}" then
                        set frontmost of w to true
                        set selected of t to true
                        activate
                        return true
                    end if
                end repeat
            end repeat
        end tell
        return false
        "#,
        tty_path
    );

    let result = Command::new("osascript")
        .args(["-e", &terminal_script])
        .output();

    if let Ok(output) = result {
        if String::from_utf8_lossy(&output.stdout).trim() == "true" {
            return;
        }
    }

    // Try iTerm2 - double activate to ensure space switch
    let iterm_script = format!(
        r#"
        tell application "iTerm2"
            set windowList to every window
            repeat with w in windowList
                set tabList to every tab of w
                repeat with t in tabList
                    set sessionList to every session of t
                    repeat with s in sessionList
                        if tty of s is "{}" then
                            activate
                            delay 0.1
                            select w
                            select t
                            select s
                            activate
                            return true
                        end if
                    end repeat
                end repeat
            end repeat
        end tell
        return false
        "#,
        tty_path
    );

    let _ = Command::new("osascript")
        .args(["-e", &iterm_script])
        .output();
}

fn focus_terminal_by_pid(pid: u32) {
    if let Some(tty) = get_process_tty(pid) {
        focus_terminal_by_tty(&tty);
    }
}

fn cmd_focus(pid: u32) -> Result<()> {
    logging::init();
    logging::log(&format!("[focus] requested pid={}", pid));
    focus_terminal_by_pid(pid);
    Ok(())
}

/// Signals each task with everything it spawned: stopping only the wrapper
/// shell would orphan the server or poll loop it runs. Only Bash tasks of
/// live agents are touched, whatever PIDs are passed.
fn cmd_stop_tasks(pids: &[u32]) -> Result<()> {
    logging::init();
    let processes = load_process_table();
    for &agent_pid in pids {
        let is_agent = processes
            .iter()
            .any(|process| process.pid == agent_pid && classify_agent_process(process).is_some());
        if !is_agent {
            continue;
        }
        // Run from a Claude Bash tool call, its own wrapper is one of the tasks.
        let own_chain = own_call_chain(&processes, agent_pid);
        for task in agent_tasks(&processes, agent_pid)
            .into_iter()
            .filter(|task| !own_chain.contains(&task.pid))
        {
            let mut tree = descendant_pids(&processes, task.pid);
            tree.push(task.pid);
            for pid in tree {
                unsafe {
                    libc::kill(pid as i32, libc::SIGTERM);
                }
            }
            logging::log(&format!(
                "[tasks] stopped task pid={} of agent pid={}",
                task.pid, agent_pid
            ));
        }
    }
    Ok(())
}

fn get_instance_items() -> Vec<(u32, u64, f32, String)> {
    let mut items = Vec::new();
    if let Ok(entries) = fs::read_dir(runtime_dir::pids_dir()) {
        for entry in entries.filter_map(|e| e.ok()) {
            let pid: u32 = entry.file_name().to_string_lossy().parse().unwrap_or(0);
            if pid > 0 {
                let age = get_file_age(&entry.path()).unwrap_or(0);
                let cpu = get_process_cpu(pid);
                let location = format_process_location(pid);
                items.push((pid, age, cpu, location));
            }
        }
    }
    items
}

fn quit_app() {
    unsafe {
        let app: objc_utils::Id = msg_send![class!(NSApplication), sharedApplication];
        if app.is_null() {
            return;
        }
        let _: () = msg_send![app, terminate: objc_utils::NIL];
    }
}

fn cmd_menubar() -> Result<()> {
    // Initialize logging
    logging::init();
    logging::log("[main] Starting menubar app");

    ensure_running_from_applications();

    if !is_installed() {
        run_first_time_setup()?;
        if !is_installed() {
            return Ok(());
        }
    }

    // Load settings and initialize sleep prevention state
    let app_settings = settings::AppSettings::load();
    MANUAL_SLEEP_PREVENTION.store(app_settings.sleep_prevention.enabled, Ordering::SeqCst);
    logging::log(&format!(
        "[main] Loaded settings: sleep_prevention={}",
        app_settings.sleep_prevention.enabled
    ));

    let mut event_loop = EventLoopBuilder::new().build();
    event_loop.set_activation_policy(ActivationPolicy::Accessory);
    let tick_proxy = event_loop.create_proxy();

    let initial_instances = get_instance_items();
    let manual_enabled = MANUAL_SLEEP_PREVENTION.load(Ordering::SeqCst);

    notifications::init_click_handler();

    // Initialize dictation manager
    let mut dictation_manager = DictationManager::new();

    // Create a minimal menu for right-click, but show popover on left-click
    let minimal_menu = Menu::new();
    let settings_item = MenuItem::new("Settings...", true, None);
    let settings_item_id = settings_item.id().clone();
    let _ = minimal_menu.append(&settings_item);
    let quit_item = MenuItem::new("Quit", true, None);
    let quit_item_id = quit_item.id().clone();
    let _ = minimal_menu.append(&quit_item);

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(minimal_menu))
        .with_menu_on_left_click(false) // Left-click shows popover, right-click shows menu
        .with_title(create_tray_title(initial_instances.len(), manual_enabled))
        .with_tooltip("Agent Session Pilot")
        .build()?;

    let menu_channel = MenuEvent::receiver();
    let tray_event_channel = TrayIconEvent::receiver();

    // Initialize popover window
    let mut popover = popover::PopoverWindow::new();

    // Register global hotkeys
    let hotkey_manager = GlobalHotKeyManager::new().unwrap();
    let hotkey_active = HotKey::new(
        Some(Modifiers::CONTROL | Modifiers::ALT | Modifiers::SUPER),
        Code::KeyJ,
    );
    let hotkey_inactive = HotKey::new(
        Some(Modifiers::CONTROL | Modifiers::ALT | Modifiers::SUPER),
        Code::KeyL,
    );
    let hotkey_active_id = hotkey_active.id();
    let hotkey_inactive_id = hotkey_inactive.id();
    hotkey_manager.register(hotkey_active).unwrap();
    hotkey_manager.register(hotkey_inactive).unwrap();
    let hotkey_receiver = GlobalHotKeyEvent::receiver();

    start_clamshell_notifications();

    std::thread::spawn(move || {
        let mut tick_counter = 0u64;
        let _ = tick_proxy.send_event(());

        loop {
            std::thread::sleep(Duration::from_millis(100));
            tick_counter += 1;

            if LID_JUST_CLOSED.swap(false, Ordering::SeqCst) {
                on_lid_closed();
            }

            if tick_counter.is_multiple_of(100) {
                cleanup_stale_pids();
                menubar_sync_sleep();
            }

            if tick_counter.is_multiple_of(300)
                && check_thermal_warning() {
                    let _ = set_sleep_disabled(false);
                    logging::log("[thermal] Sleep re-enabled due to thermal warning");
                }

            let _ = tick_proxy.send_event(());
        }
    });

    let mut last_update = std::time::Instant::now() - Duration::from_secs(10);

    let mut click_check_counter = 0u64;
    let mut onboarding_checked = false;
    event_loop.run(move |event, _, control_flow| {
        // Drive updates from the tick thread to avoid relying on user input events.
        *control_flow = ControlFlow::Wait;

        if !onboarding_checked {
            if let Event::NewEvents(StartCause::Init) = event {
                onboarding_checked = true;
                run_onboarding_if_needed(false);
                let dictation_available = dictation_manager.is_available();
                let dictation_enabled = dictation_manager.is_enabled();
                logging::log(&format!(
                    "[dictation] available={}, enabled={}",
                    dictation_available, dictation_enabled
                ));
                if dictation_available {
                    if let Err(e) = dictation_manager.start() {
                        logging::log(&format!("[dictation] Failed to start: {}", e));
                    }
                }
            }
        }

        click_check_counter += 1;
        if click_check_counter.is_multiple_of(100) {
            eprintln!("[DEBUG] Event loop iteration #{}", click_check_counter);
        }
        while let Ok(menu_event) = menu_channel.try_recv() {
            if menu_event.id == settings_item_id {
                logging::log("[menu] Settings selected");
                popover.hide();
                if let Some(new_settings) = settings::window::show_settings() {
                    // Update manual sleep prevention based on settings.
                    // Interactive: the user just clicked Save, never
                    // force-sleep a lid-closed (docked) Mac from here.
                    MANUAL_SLEEP_PREVENTION
                        .store(new_settings.sleep_prevention.enabled, Ordering::SeqCst);
                    let _ = sync_sleep_state_impl(
                        "settings",
                        new_settings.sleep_prevention.enabled,
                        true,
                    );
                    logging::log(&format!(
                        "[menu] Settings saved: sleep_enabled={}, model={}",
                        new_settings.sleep_prevention.enabled, new_settings.speech_to_text.model
                    ));

                    // If the selected dictation model isn't downloaded yet,
                    // offer to download it now, then pick it up.
                    dictation::ensure_selected_model_downloaded();
                    apply_dictation_settings(&mut dictation_manager);
                }
            } else if menu_event.id == quit_item_id {
                logging::log("[menu] Quit selected");
                dictation_manager.stop();
                quit_app();
                logging::log("[menu] Forcing process exit");
                unsafe {
                    libc::_exit(0);
                }
            }
        }

        // Check for tray events every iteration
        while let Ok(tray_event) = tray_event_channel.try_recv() {
            eprintln!("[TRAY EVENT] {:?}", tray_event);
            logging::log(&format!("[tray] EVENT: {:?}", tray_event));
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Down,
                rect,
                ..
            } = tray_event
            {
                logging::log(&format!("[tray] Left click at rect: {:?}", rect));
                if popover.is_visible() {
                    popover.hide();
                } else {
                    let icon_rect = objc_utils::tray_rect_to_appkit((
                        rect.position.x,
                        rect.position.y,
                        rect.size.width as f64,
                        rect.size.height as f64,
                    ));
                    let pstate = popover::PopoverState {
                        manual_enabled: MANUAL_SLEEP_PREVENTION.load(Ordering::SeqCst),
                        instances: get_instance_items(),
                        inactive: get_inactive_agent_pids(),
                        thermal_warning: check_thermal_warning(),
                        dictation_enabled: dictation_manager.is_enabled(),
                        dictation_available: dictation_manager.is_available(),
                        sleep_disabled: is_sleep_disabled(),
                    };
                    popover.show(icon_rect, &pstate);
                }
            }
        }

        // Update dictation manager (handles Fn+Space events)
        dictation_manager.update();

        if last_update.elapsed() >= Duration::from_secs(2) {
            last_update = std::time::Instant::now();

            let instances = get_instance_items();
            let manual_enabled = MANUAL_SLEEP_PREVENTION.load(Ordering::SeqCst);

            tray.set_title(Some(&create_tray_title(instances.len(), manual_enabled)));

            notifications::drain_and_post();
        }

        // Menu events commented out - we use popover instead
        // The menu handling code has been removed since we no longer attach a menu

        // Handle global hotkeys
        if let Ok(event) = hotkey_receiver.try_recv() {
            if event.state == global_hotkey::HotKeyState::Pressed {
                logging::log(&format!("[hotkey] Pressed id={}", event.id));
                if event.id == hotkey_active_id {
                    let instances = get_instance_items();
                    if !instances.is_empty() {
                        let idx =
                            CURRENT_PID_INDEX.fetch_add(1, Ordering::SeqCst) % instances.len();
                        focus_terminal_by_pid(instances[idx].0);
                    }
                } else if event.id == hotkey_inactive_id {
                    let inactive = get_inactive_agent_pids();
                    if !inactive.is_empty() {
                        let idx =
                            CURRENT_INACTIVE_INDEX.fetch_add(1, Ordering::SeqCst) % inactive.len();
                        focus_terminal_by_pid(inactive[idx]);
                    }
                }
            }
        }
    });
}

/// Pick up a changed dictation shortcut or model in a running listener.
fn apply_dictation_settings(dictation_manager: &mut DictationManager) {
    let was_available = dictation_manager.is_available();
    dictation_manager.reload_transcriber();
    dictation_manager.reload_hotkey();
    if !was_available && dictation_manager.is_available() {
        if let Err(e) = dictation_manager.start() {
            logging::log(&format!("[dictation] Failed to start: {}", e));
        }
    }
}

fn settings_modified_time() -> Option<std::time::SystemTime> {
    fs::metadata(settings::AppSettings::settings_path())
        .and_then(|metadata| metadata.modified())
        .ok()
}

fn cmd_agent() -> Result<()> {
    logging::init();
    logging::log("[agent] Starting background agent");

    let _agent_lock = match acquire_agent_lock() {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            logging::log("[agent] Another agent is already running; exiting");
            return Ok(());
        }
        Err(e) => {
            logging::log(&format!("[agent] Failed to acquire lock: {}", e));
            return Ok(());
        }
    };

    unsafe {
        let _: objc_utils::Id = msg_send![class!(NSApplication), sharedApplication];
    }
    forward_quit_to_menu_bar_app();
    // The Swift menu bar app moves itself to /Applications before spawning
    // the agent; asking here too only exited the agent and left the
    // translocated app running.

    run_onboarding_if_needed(true);

    // Load settings and initialize sleep prevention state
    let app_settings = settings::AppSettings::load();
    MANUAL_SLEEP_PREVENTION.store(app_settings.sleep_prevention.enabled, Ordering::SeqCst);
    logging::log(&format!(
        "[agent] Loaded settings: sleep_prevention={}",
        app_settings.sleep_prevention.enabled
    ));

    start_clamshell_notifications();
    notifications::init_click_handler();

    let mut dictation_manager = DictationManager::new();
    let dictation_available = dictation_manager.is_available();
    let dictation_enabled = dictation_manager.is_enabled();
    logging::log(&format!(
        "[agent] dictation available={}, enabled={}",
        dictation_available, dictation_enabled
    ));
    if dictation_available {
        if let Err(e) = dictation_manager.start() {
            logging::log(&format!("[agent] Failed to start dictation: {}", e));
        }
    }

    auto_resume::spawn();

    let mut settings_modified = settings_modified_time();
    let home = resolve_user_home().ok();
    monitor::spawn();
    let mut tick_counter = 0u64;

    loop {
        dictation_manager.update();
        objc_utils::pump_run_loop_once();
        std::thread::sleep(Duration::from_millis(50));
        tick_counter += 1;

        // Every 1s: cleanup stale PIDs, sync sleep state, post notifications
        if tick_counter.is_multiple_of(20) {
            cleanup_stale_pids();
            menubar_sync_sleep();
            notifications::drain_and_post();
        }

        // Every 3s: thermal check + lid close
        if tick_counter.is_multiple_of(60) {
            if check_thermal_warning() {
                let _ = set_sleep_disabled(false);
                logging::log("[agent][thermal] Sleep re-enabled due to thermal warning");
            }

            if LID_JUST_CLOSED.swap(false, Ordering::SeqCst) {
                on_lid_closed();
            }
        }

        // At startup: an `asp` on the PATH left as a copy by an older
        // install, or as a link to an app since moved, becomes a link that
        // follows the app's updates.
        if tick_counter == 1 && installed(Path::new("/usr/local/bin/asp")) {
            match sync_installed_cli() {
                Ok(true) => logging::log("[cli] /usr/local/bin/asp now links to the app"),
                Ok(false) => {}
                Err(e) => logging::log(&format!("[cli] Could not link /usr/local/bin/asp: {e}")),
            }
        }

        // At startup, then every 60s: hook up Claude Code profiles
        // (CLAUDE_CONFIG_DIR) created or first used since the install.
        if tick_counter % 1200 == 1 {
            if let Some(home) = &home {
                for settings_file in install_claude_profile_hooks(home) {
                    logging::log(&format!(
                        "[hooks] Added keep-awake hooks to {}",
                        settings_file.display()
                    ));
                }
            }
        }

        // Every 1s: the Settings window runs as a separate `asp settings`
        // process, so apply its saved changes (dictation shortcut, model,
        // sleep prevention) as soon as settings.json changes on disk.
        if tick_counter.is_multiple_of(20) {
            let modified = settings_modified_time();
            if modified != settings_modified {
                settings_modified = modified;
                let new_settings = settings::AppSettings::load();
                MANUAL_SLEEP_PREVENTION
                    .store(new_settings.sleep_prevention.enabled, Ordering::SeqCst);
                apply_dictation_settings(&mut dictation_manager);
                logging::log(&format!(
                    "[agent] Settings changed: shortcut={}, model={}",
                    new_settings.resolved_hotkey().label,
                    new_settings.speech_to_text.model
                ));
            }
        }
    }
}

/// The agent lives in the app bundle, so LaunchServices lists it as a second
/// "Agent Session Pilot" and `quit app "AgentsSleepPreventer"` (AppleScript,
/// launchers, logout) reaches it. It pumps events itself instead of running
/// NSApplication, which is what installs AppKit's quit handler, so the quit
/// was refused (-1708) and the app kept running. Hand it to the menu bar app
/// that started this agent: quitting it stops the agent too.
fn forward_quit_to_menu_bar_app() {
    extern "C" fn handle_quit(
        _: &objc::runtime::Object,
        _: objc::runtime::Sel,
        _: objc_utils::Id,
        _: objc_utils::Id,
    ) {
        logging::log("[agent] Quit requested");
        if !terminate_menu_bar_app() {
            std::process::exit(0);
        }
    }
    const CORE_EVENT_CLASS: u32 = u32::from_be_bytes(*b"aevt");
    const QUIT_APPLICATION: u32 = u32::from_be_bytes(*b"quit");

    let Some(mut decl) = objc::declare::ClassDecl::new("ASPQuitHandler", class!(NSObject)) else {
        return;
    };
    unsafe {
        decl.add_method(
            sel!(handleQuit:withReplyEvent:),
            handle_quit
                as extern "C" fn(&objc::runtime::Object, objc::runtime::Sel, objc_utils::Id, objc_utils::Id),
        );
        let handler: objc_utils::Id = msg_send![decl.register(), new];
        let manager: objc_utils::Id =
            msg_send![class!(NSAppleEventManager), sharedAppleEventManager];
        let _: () = msg_send![manager,
            setEventHandler: handler
            andSelector: sel!(handleQuit:withReplyEvent:)
            forEventClass: CORE_EVENT_CLASS
            andEventID: QUIT_APPLICATION];
    }
}

/// Asks the parent process to quit when it is this bundle's menu bar app;
/// false when the agent runs on its own.
fn terminate_menu_bar_app() -> bool {
    unsafe {
        let parent: objc_utils::Id = msg_send![class!(NSRunningApplication),
            runningApplicationWithProcessIdentifier: libc::getppid()];
        if parent.is_null() {
            return false;
        }
        let parent_bundle: objc_utils::Id = msg_send![parent, bundleIdentifier];
        let bundle: objc_utils::Id = msg_send![class!(NSBundle), mainBundle];
        let own_bundle: objc_utils::Id = msg_send![bundle, bundleIdentifier];
        let same_bundle = objc_utils::nsstring_to_string(parent_bundle)
            .is_some_and(|id| Some(id) == objc_utils::nsstring_to_string(own_bundle));
        if !same_bundle {
            return false;
        }
        let sent: objc::runtime::BOOL = msg_send![parent, terminate];
        sent == objc::runtime::YES
    }
}

fn acquire_agent_lock() -> Result<Option<std::fs::File>> {
    let lock_dir = dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("AgentsSleepPreventer");
    fs::create_dir_all(&lock_dir)?;
    let lock_path = lock_dir.join("agent.lock");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    let fd = file.as_raw_fd();
    let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Ok(None);
    }
    let _ = file.set_len(0);
    let _ = writeln!(file, "pid={}", std::process::id());
    Ok(Some(file))
}

fn ask_yes_no(prompt: &str) -> bool {
    use std::io::{self, BufRead};
    print!("{} [Y/n]: ", prompt);
    let _ = io::Write::flush(&mut io::stdout());
    let stdin = io::stdin();
    let answer = stdin
        .lock()
        .lines()
        .next()
        .and_then(|l| l.ok())
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    answer.is_empty() || answer == "y" || answer == "yes"
}

/// Whether something is at this path, even a link to nothing (`exists`
/// follows links, so a broken one was never repaired).
fn installed(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Puts `asp` on the PATH as links to the app's binary, so the command
/// follows every Sparkle update (copies stayed at the version of the last
/// `asp install`: 5.2.1 under a 5.4.2 app).
fn sync_installed_cli() -> Result<bool> {
    let binary = if Path::new(APP_BINARY_PATH).exists() {
        PathBuf::from(APP_BINARY_PATH)
    } else {
        std::env::current_exe().context("Could not find current executable")?
    };
    fs::create_dir_all("/usr/local/bin")?;

    let mut updated = false;
    for target in [
        Path::new("/usr/local/bin/asp"),
        Path::new("/usr/local/bin/agents-sleep-preventer"),
    ] {
        if binary == target || fs::read_link(target).ok().as_deref() == Some(binary.as_path()) {
            continue;
        }
        let _ = fs::remove_file(target);
        std::os::unix::fs::symlink(&binary, target).with_context(|| {
            format!("Failed to link {} to {}", target.display(), binary.display())
        })?;
        updated = true;
    }

    let _ = fs::remove_file("/usr/local/bin/claude-sleep-preventer");

    Ok(updated)
}

fn cmd_install(auto_yes: bool) -> Result<()> {
    let home = resolve_user_home()?;
    let hooks_dir = home.join(".claude").join("hooks");
    let settings_file = home.join(".claude").join("settings.json");
    let launch_agents_dir = home.join("Library/LaunchAgents");

    match sync_installed_cli() {
        Ok(true) => println!("Updated /usr/local/bin/asp"),
        Ok(false) => {}
        Err(e) => eprintln!("Warning: could not update /usr/local/bin/asp: {}", e),
    }

    fs::create_dir_all(&hooks_dir)?;

    let prevent_script = format!(
        "#!/bin/bash\n[ -x \"{}\" ] && \"{}\" start 2>/dev/null || true\n",
        APP_BINARY_PATH, APP_BINARY_PATH
    );
    let refresh_script = format!(
        "#!/bin/bash\n[ -x \"{}\" ] && \"{}\" refresh 2>/dev/null || true\n",
        APP_BINARY_PATH, APP_BINARY_PATH
    );
    let allow_script = format!(
        "#!/bin/bash\n[ -x \"{}\" ] && \"{}\" stop 2>/dev/null || true\n",
        APP_BINARY_PATH, APP_BINARY_PATH
    );
    // Forwards the hook JSON (with the "message" field) from stdin.
    let attention_script = format!(
        "#!/bin/bash\n[ -x \"{}\" ] && cat | \"{}\" attention 2>/dev/null || true\n",
        APP_BINARY_PATH, APP_BINARY_PATH
    );

    fs::write(hooks_dir.join("prevent-sleep.sh"), prevent_script)?;
    fs::write(hooks_dir.join("refresh-sleep.sh"), refresh_script)?;
    fs::write(hooks_dir.join("allow-sleep.sh"), allow_script)?;
    fs::write(hooks_dir.join("agent-attention.sh"), attention_script)?;
    write_interrupted_hook_script(&hooks_dir)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for script in [
            "prevent-sleep.sh",
            "refresh-sleep.sh",
            "allow-sleep.sh",
            "agent-attention.sh",
        ] {
            fs::set_permissions(hooks_dir.join(script), fs::Permissions::from_mode(0o755))?;
        }

        fix_user_ownership(&hooks_dir);
    }

    println!("Setting up passwordless sudo for pmset...");
    // Get the real user (not root) for the sudoers entry
    let real_user = resolve_real_user()
        .or_else(|| std::env::var("USER").ok().filter(|user| user != "root"))
        .context("Could not determine which user should receive passwordless pmset access")?;
    // Restricted to the exact pmset command lines the app runs; anything else
    // still requires a password.
    let sudoers_content = format!(
        "{} ALL=(root) NOPASSWD: /usr/bin/pmset -a disablesleep 0, /usr/bin/pmset -a disablesleep 1, /usr/bin/pmset -a sleep 5, /usr/bin/pmset sleepnow\n",
        real_user
    );

    // Write directly if we're root, otherwise use sudo
    let is_root = unsafe { libc::geteuid() == 0 };
    let mut child = if is_root {
        Command::new("tee")
            .arg("/etc/sudoers.d/agents-pmset")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()?
    } else {
        Command::new("sudo")
            .args(["tee", "/etc/sudoers.d/agents-pmset"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()?
    };

    if let Some(stdin) = child.stdin.as_mut() {
        stdin.write_all(sudoers_content.as_bytes())?;
    }
    child.wait()?;

    if is_root {
        Command::new("chmod")
            .args(["440", "/etc/sudoers.d/agents-pmset"])
            .output()?;
        let _ = Command::new("rm")
            .args(["-f", "/etc/sudoers.d/claude-pmset"])
            .output();
    } else {
        Command::new("sudo")
            .args(["chmod", "440", "/etc/sudoers.d/agents-pmset"])
            .output()?;
        let _ = Command::new("sudo")
            .args(["rm", "-f", "/etc/sudoers.d/claude-pmset"])
            .output();
    }

    // A malformed sudoers file can break sudo system-wide; validate and roll
    // back rather than leave a bad file behind.
    let visudo_args = ["/usr/sbin/visudo", "-c", "-f", "/etc/sudoers.d/agents-pmset"];
    let visudo = if is_root {
        Command::new(visudo_args[0]).args(&visudo_args[1..]).output()?
    } else {
        Command::new("sudo").args(visudo_args).output()?
    };
    if !visudo.status.success() {
        if is_root {
            let _ = Command::new("rm")
                .args(["-f", "/etc/sudoers.d/agents-pmset"])
                .output();
        } else {
            let _ = Command::new("sudo")
                .args(["rm", "-f", "/etc/sudoers.d/agents-pmset"])
                .output();
        }
        anyhow::bail!(
            "Generated sudoers file failed visudo validation and was removed: {}",
            String::from_utf8_lossy(&visudo.stderr).trim()
        );
    }

    println!("Configuring coding agent hooks...");

    install_claude_hooks(&settings_file, &hooks_dir)?;

    #[cfg(unix)]
    fix_user_ownership(&settings_file);

    for profile_settings in install_claude_profile_hooks(&home) {
        #[cfg(unix)]
        fix_user_ownership(&profile_settings);
    }

    println!("Configuring CLI agent hooks...");
    install_codex_hooks(&home, APP_BINARY_PATH)?;

    println!("Configuring Hermes hooks...");
    let hermes_profiles = install_hermes_hooks(&home, APP_BINARY_PATH)?;
    if hermes_profiles == 0 {
        println!("  No Hermes config.yaml found; skipping Hermes hook configuration");
    }

    if is_root {
        Command::new("pmset").args(["-a", "sleep", "5"]).output()?;
        Command::new("pmset")
            .args(["-a", "disablesleep", "0"])
            .output()?;
    } else {
        Command::new("sudo")
            .args(["pmset", "-a", "sleep", "5"])
            .output()?;
        Command::new("sudo")
            .args(["pmset", "-a", "disablesleep", "0"])
            .output()?;
    }

    println!();
    if auto_yes || ask_yes_no("Launch menu bar app at login?") {
        fs::create_dir_all(&launch_agents_dir)?;

        let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>com.charlontank.agents-sleep-preventer</string>
    <key>ProgramArguments</key>
    <array>
        <string>/usr/bin/open</string>
        <string>/Applications/AgentsSleepPreventer.app</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
</dict>
</plist>"#;

        let plist_path = launch_agents_dir.join("com.charlontank.agents-sleep-preventer.plist");
        fs::write(&plist_path, plist)?;

        println!("  Created LaunchAgent for login startup");
        println!("  Note: Copy AgentsSleepPreventer.app to /Applications");
    }

    println!("\n✅ Installation complete!");
    println!("\nRestart your coding agents to activate.");
    println!("\nCommands:");
    println!("  asp status   - Show current state");
    println!("  asp cleanup  - Clean up stale PIDs");
    println!("  asp reset    - Force enable sleep");
    println!("  asp menubar  - Run native menu bar");
    println!("  asp daemon   - Run background daemon");

    // Try to launch the app
    let _ = Command::new("open")
        .arg("/Applications/AgentsSleepPreventer.app")
        .spawn();

    Ok(())
}

fn cmd_uninstall(keep_model: bool, keep_hooks: bool, keep_data: bool) -> Result<()> {
    let home = resolve_user_home()?;
    let hooks_dir = home.join(".claude").join("hooks");
    let launch_agents_dir = home.join("Library/LaunchAgents");

    // Remove hook scripts (unless keeping hooks)
    if !keep_hooks {
        let _ = fs::remove_file(hooks_dir.join("prevent-sleep.sh"));
        let _ = fs::remove_file(hooks_dir.join("refresh-sleep.sh"));
        let _ = fs::remove_file(hooks_dir.join("allow-sleep.sh"));
        let _ = fs::remove_file(hooks_dir.join("agent-attention.sh"));
        let _ = fs::remove_file(hooks_dir.join("agent-interrupted.sh"));

        // Remove ASP-owned hooks from every Claude profile, preserving user hooks
        for dir in claude_config_dirs(&home) {
            let settings_file = dir.join("settings.json");
            if remove_claude_hooks(&settings_file) {
                println!("Removed ASP hooks from {}", settings_file.display());
            }
        }
        if remove_codex_hooks(&home)? {
            println!("Removed Codex hooks");
        }
        let hermes_removed = remove_hermes_hooks(&home)?;
        if hermes_removed > 0 {
            println!("Removed Hermes hook scripts");
        }
        println!("Removed coding agent hooks");
    }

    // Remove LaunchAgents
    for label in [
        "com.charlontank.agents-sleep-preventer.plist",
        "com.charlontank.claude-sleep-preventer.plist",
    ] {
        let plist_path = launch_agents_dir.join(label);
        if plist_path.exists() {
            let _ = Command::new("launchctl")
                .args(["unload", plist_path.to_str().unwrap()])
                .output();
            let _ = fs::remove_file(&plist_path);
            println!("Removed LaunchAgent {}", label);
        }
    }

    // Remove sudoers config
    for sudoers_path in ["/etc/sudoers.d/agents-pmset", "/etc/sudoers.d/claude-pmset"] {
        Command::new("sudo")
            .args(["rm", "-f", sudoers_path])
            .output()?;
    }

    // Remove PID tracking, attention and notification spool directories
    for dir in [
        runtime_dir::pids_dir(),
        runtime_dir::attention_dir(),
        runtime_dir::notifications_dir(),
    ] {
        let _ = fs::remove_dir_all(dir);
    }
    for dir in runtime_dir::LEGACY_TMP_DIRS {
        let _ = fs::remove_dir_all(dir);
    }

    // Reset sleep settings
    Command::new("sudo")
        .args(["pmset", "-a", "disablesleep", "0"])
        .output()?;

    // Remove app data and preferences (unless keeping data)
    if !keep_data {
        for app_support in [
            home.join("Library/Application Support/AgentsSleepPreventer"),
            home.join("Library/Application Support/ClaudeSleepPreventer"),
        ] {
            if app_support.exists() {
                if keep_model {
                    if let Ok(entries) = fs::read_dir(&app_support) {
                        for entry in entries.flatten() {
                            let name = entry.file_name();
                            if name == std::ffi::OsStr::new("models") {
                                continue;
                            }
                            let path = entry.path();
                            if path.is_dir() {
                                let _ = fs::remove_dir_all(&path);
                            } else {
                                let _ = fs::remove_file(&path);
                            }
                        }
                    }
                    println!("Removed app data (kept Whisper model)");
                } else {
                    let _ = fs::remove_dir_all(&app_support);
                    println!("Removed app data and Whisper model");
                }
            }
        }

        // Remove logs
        let _ = fs::remove_dir_all(home.join("Library/Logs/AgentsSleepPreventer"));
        let _ = fs::remove_dir_all(home.join("Library/Logs/ClaudeSleepPreventer"));
        println!("Removed logs");
    }

    // Remove the app from /Applications
    Command::new("sudo")
        .args([
            "rm",
            "-rf",
            "/Applications/AgentsSleepPreventer.app",
            "/Applications/ClaudeSleepPreventer.app",
        ])
        .output()?;
    println!("Removed app from /Applications");

    let _ = fs::remove_file("/usr/local/bin/asp");
    let _ = fs::remove_file("/usr/local/bin/agents-sleep-preventer");
    let _ = fs::remove_file("/usr/local/bin/claude-sleep-preventer");

    println!("Uninstalled successfully");

    Ok(())
}

fn cmd_settings() -> Result<()> {
    logging::init();
    logging::log("[settings] Opening settings window");

    // Initialize NSApplication for GUI
    unsafe {
        let _: objc_utils::Id = msg_send![class!(NSApplication), sharedApplication];
    }

    if let Some(new_settings) = settings::window::show_settings() {
        logging::log(&format!(
            "[settings] Settings saved: sleep_enabled={}, language={}, model={}",
            new_settings.sleep_prevention.enabled,
            new_settings.speech_to_text.language,
            new_settings.speech_to_text.model
        ));
        // Apply immediately; interactive: the user is present, never
        // force-sleep a lid-closed (docked) Mac from a settings change.
        let _ = sync_sleep_state_impl("settings", new_settings.sleep_prevention.enabled, true);
        // Offer to download the selected model if it isn't present yet.
        dictation::ensure_selected_model_downloaded();
    } else {
        logging::log("[settings] Settings cancelled");
    }

    Ok(())
}

fn cmd_debug() -> Result<()> {
    println!("sysinfo processes:");
    let sys = System::new_all();
    for (pid, proc) in sys.processes() {
        let name = proc.name().to_string_lossy();
        let lower = name.to_lowercase();
        if lower.contains("claude") || lower.contains("codex") || lower.contains("hermes") {
            println!("  PID {}: name={:?}", pid.as_u32(), name);
        }
    }

    println!("\nps command:");
    let output = Command::new("ps")
        .args(["-eo", "pid=,ppid=,comm=,args="])
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let lower = line.to_lowercase();
        if lower.contains("claude") || lower.contains("codex") || lower.contains("hermes") {
            println!("  {}", line.trim());
        }
    }

    println!("\nDetected agent PIDs:");
    for process in get_all_agent_processes() {
        let kind = match classify_agent_process(&process) {
            Some(AgentKind::Claude) => "claude",
            Some(AgentKind::Codex) => "codex",
            Some(AgentKind::Hermes) => "hermes",
            None => "unknown",
        };
        println!(
            "  PID {}: kind={}, ppid={}, args={}",
            process.pid, kind, process.ppid, process.args
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hermes_process(args: &str) -> ProcessInfo {
        ProcessInfo {
            pid: 42,
            ppid: 1,
            arg0: args.split_whitespace().next().unwrap_or_default().to_string(),
            args: args.to_string(),
        }
    }

    fn unique_test_dir(label: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("asp-{label}-{}-{id}", std::process::id()))
    }

    #[test]
    fn set_codex_hooks_feature_adds_current_flag() {
        let updated = set_codex_hooks_feature("model = \"gpt-5.5\"\n");

        assert_eq!(updated, "model = \"gpt-5.5\"\n\n[features]\nhooks = true\n");
    }

    #[test]
    fn set_codex_hooks_feature_replaces_deprecated_flag() {
        let config = "\
model = \"gpt-5.5\"

[features]
unified_exec = true
codex_hooks = true

[plugins.github]
enabled = true
";

        let updated = set_codex_hooks_feature(config);

        assert!(!updated.contains("codex_hooks"));
        assert!(updated.contains("[features]\nunified_exec = true\nhooks = true"));
        assert!(updated.contains("[plugins.github]\nenabled = true"));
    }

    #[test]
    fn set_codex_hooks_feature_updates_existing_hooks_flag() {
        let config = "\
[features]
hooks = false
";

        let updated = set_codex_hooks_feature(config);

        assert_eq!(updated, "[features]\nhooks = true\n");
    }

    #[test]
    fn install_claude_hooks_preserves_user_hooks_and_adds_subagent_events() {
        let dir = unique_test_dir("claude-hooks");
        let hooks_dir = dir.join(".claude/hooks");
        let settings_file = dir.join(".claude/settings.json");
        fs::create_dir_all(&hooks_dir).unwrap();
        fs::write(
            &settings_file,
            r#"{
                "model": "opus",
                "hooks": {
                    "PostToolUse": [
                        { "matcher": "Write|Edit",
                          "hooks": [{ "type": "command", "command": "/Users/me/.claude/hooks/wikillm-memory-sync.sh" }] }
                    ],
                    "Stop": [
                        { "hooks": [{ "type": "command", "command": "/Users/me/.claude/hooks/allow-sleep.sh" }] }
                    ]
                }
            }"#,
        )
        .unwrap();

        install_claude_hooks(&settings_file, &hooks_dir).unwrap();

        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&settings_file).unwrap()).unwrap();
        assert_eq!(json["model"], "opus");
        let hooks = &json["hooks"];
        // User hook preserved alongside the appended ASP group
        assert!(hook_value_contains_marker(
            &hooks["PostToolUse"],
            &["wikillm-memory-sync.sh"]
        ));
        assert!(hook_value_contains_marker(
            &hooks["PostToolUse"],
            &["refresh-sleep.sh"]
        ));
        assert_eq!(hooks["PostToolUse"].as_array().unwrap().len(), 2);
        // Old ASP Stop group replaced, not duplicated
        assert_eq!(hooks["Stop"].as_array().unwrap().len(), 1);
        // New turns reset the task clock; everything else only refreshes
        assert!(hook_value_contains_marker(
            &hooks["UserPromptSubmit"],
            &["prevent-sleep.sh"]
        ));
        for event in ["SubagentStart", "SubagentStop"] {
            assert!(hook_value_contains_marker(
                &hooks[event],
                &["refresh-sleep.sh"]
            ));
        }

        // Idempotent: a second install must not duplicate ASP groups
        install_claude_hooks(&settings_file, &hooks_dir).unwrap();
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&settings_file).unwrap()).unwrap();
        assert_eq!(json["hooks"]["PostToolUse"].as_array().unwrap().len(), 2);
        assert_eq!(json["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert_eq!(json["hooks"]["SubagentStop"].as_array().unwrap().len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_agent_process_detects_hermes_binary() {
        let process = ProcessInfo {
            pid: 42,
            ppid: 1,
            arg0: "/opt/homebrew/bin/hermes".to_string(),
            args: "/opt/homebrew/bin/hermes --profile agents-sleep-preventer gateway run"
                .to_string(),
        };

        assert_eq!(classify_agent_process(&process), Some(AgentKind::Hermes));
    }

    #[test]
    fn classify_agent_process_detects_python_module_hermes() {
        let process = ProcessInfo {
            pid: 42,
            ppid: 1,
            arg0: "/usr/bin/python3".to_string(),
            args:
                "/usr/bin/python3 -m hermes_cli.main --profile agents-sleep-preventer gateway run"
                    .to_string(),
        };

        assert_eq!(classify_agent_process(&process), Some(AgentKind::Hermes));
    }

    #[test]
    fn claude_profiles_get_keep_awake_hooks_and_lose_only_them() {
        let home = std::env::temp_dir().join(format!("asp-profiles-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(home.join(".claude/hooks")).unwrap();
        fs::write(home.join(".claude/hooks/prevent-sleep.sh"), "").unwrap();
        fs::create_dir_all(home.join(".claude-evo/projects")).unwrap();
        fs::write(
            home.join(".claude-evo/settings.json"),
            r#"{"model":"opus","hooks":{"Stop":[{"hooks":[{"type":"command","command":"/Users/x/notify.sh"}]}]}}"#,
        )
        .unwrap();
        fs::create_dir_all(home.join(".claude-backup")).unwrap();

        let evo = home.join(".claude-evo/settings.json");
        assert_eq!(install_claude_profile_hooks(&home), vec![evo.clone()]);
        assert!(claude_settings_have_asp_hooks(&evo));
        assert!(!home.join(".claude-backup/settings.json").exists());
        let settings: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&evo).unwrap()).unwrap();
        assert_eq!(settings["model"], "opus");
        assert!(settings["hooks"]["Stop"].to_string().contains("/Users/x/notify.sh"));
        assert!(settings["hooks"]["UserPromptSubmit"]
            .to_string()
            .contains(".claude/hooks/prevent-sleep.sh"));

        // Already hooked: nothing to do on the next pass.
        assert!(install_claude_profile_hooks(&home).is_empty());

        assert!(remove_claude_hooks(&evo));
        let settings: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&evo).unwrap()).unwrap();
        assert_eq!(
            settings["hooks"],
            serde_json::json!({"Stop":[{"hooks":[{"type":"command","command":"/Users/x/notify.sh"}]}]})
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn classify_agent_process_detects_versioned_claude_binary() {
        let teammate = ProcessInfo {
            pid: 42,
            ppid: 1,
            arg0: "/Users/x/.local/share/claude/versions/2.1.282".to_string(),
            args: "/Users/x/.local/share/claude/versions/2.1.282 --agent-id voice-bench@session-e6da8370 --agent-name voice-bench"
                .to_string(),
        };
        assert_eq!(classify_agent_process(&teammate), Some(AgentKind::Claude));

        let unrelated = ProcessInfo {
            pid: 43,
            ppid: 1,
            arg0: "/opt/tool/versions/2.1.282".to_string(),
            args: "/opt/tool/versions/2.1.282 serve".to_string(),
        };
        assert_eq!(classify_agent_process(&unrelated), None);
    }

    #[test]
    fn background_bash_task_keeps_idle_tree_busy() {
        // PIDs far above pid_max: ps reports no CPU for any of them.
        let agent = 9_000_001;
        let mcp_server = ProcessInfo {
            pid: 9_000_002,
            ppid: agent,
            arg0: "node".to_string(),
            args: "node /Users/x/.claude/plugins/cache/mcp-wrapper/index.mjs".to_string(),
        };
        let bench_shell = ProcessInfo {
            pid: 9_000_003,
            ppid: agent,
            arg0: "/bin/zsh".to_string(),
            args: "/bin/zsh -c source /Users/x/.claude/shell-snapshots/snapshot-zsh-1790455727484-5v3tzd.sh && eval 'python3 scripts/bench.py'"
                .to_string(),
        };

        let idle = vec![mcp_server.clone()];
        assert!(!process_tree_is_busy(&idle, agent, &HashSet::new()));

        let with_task = vec![mcp_server, bench_shell];
        assert!(process_tree_is_busy(&with_task, agent, &HashSet::new()));
    }

    #[test]
    fn agent_tasks_list_outermost_bash_tasks_with_their_command() {
        let agent = 9_000_001;
        let process = |pid, ppid, args: &str| ProcessInfo {
            pid,
            ppid,
            arg0: args.split_whitespace().next().unwrap_or_default().to_string(),
            args: args.to_string(),
        };
        let server = process(
            9_000_003,
            agent,
            "/bin/zsh -c source /Users/x/.claude-evo/shell-snapshots/snapshot-zsh-1-a.sh 2>/dev/null || true && eval 'cd ~/projects/site && python3 server.py > log 2>&1' < /dev/null && pwd -P >| /tmp/claude-39ce-cwd",
        );
        let nested = process(
            9_000_004,
            9_000_003,
            "/bin/zsh -c source /Users/x/.claude/shell-snapshots/snapshot-zsh-2-b.sh && eval 'true'",
        );
        let python = process(9_000_005, 9_000_003, "python3 server.py");
        let mcp = process(9_000_006, agent, "node /Users/x/mcp/index.mjs");
        let other_agent_task = process(
            9_000_007,
            9_000_099,
            "/bin/zsh -c source /Users/x/.claude/shell-snapshots/snapshot-zsh-3-c.sh && eval 'sleep 60'",
        );
        // Claude Code writing its shell snapshot before the first command
        let snapshot = process(
            9_000_008,
            agent,
            "/bin/zsh -c -l SNAPSHOT_FILE=/Users/x/.claude/shell-snapshots/snapshot-zsh-4-d.sh  source \"/Users/x/.zshrc\" < /dev/null",
        );

        assert_eq!(
            agent_tasks(&[server, nested, python, mcp, other_agent_task, snapshot], agent),
            vec![AgentTask {
                pid: 9_000_003,
                command: "python3 server.py > log 2>&1".to_string(),
            }]
        );
    }

    #[test]
    fn claude_task_command_is_capped_for_long_inline_scripts() {
        let script = "é".repeat(500);
        let command = claude_task_command(&format!(
            "/bin/zsh -c source /x/shell-snapshots/snapshot-zsh-1-a.sh && eval 'python3 -c \"{script}\"'"
        ));
        assert_eq!(command.chars().count(), TASK_COMMAND_MAX_CHARS + 1);
        assert!(command.ends_with('…'));
    }

    #[test]
    fn claude_task_command_unescapes_quotes_and_keeps_unwrapped_args() {
        assert_eq!(
            claude_task_command(
                "/bin/zsh -c source /x/shell-snapshots/snapshot-zsh-1-a.sh && eval 'echo '\\''hi'\\''; sleep 5' < /dev/null && pwd -P >| /tmp/c"
            ),
            "echo 'hi'; sleep 5"
        );
        assert_eq!(
            claude_task_command("/bin/zsh -c cd /x; for i in 1 2; do sleep 1; done"),
            "/bin/zsh -c cd /x; for i in 1 2; do sleep 1; done"
        );
        // An inline script's newlines and tabs, as the process table reads them
        assert_eq!(
            claude_task_command(&one_line(
                "/bin/zsh -c source /x/shell-snapshots/snapshot-zsh-1-a.sh && eval 'python3 -c \"\nimport sys\n\tprint(1)\"'"
            )),
            "python3 -c \" import sys  print(1)\""
        );
    }

    #[test]
    fn parse_duration_minutes_accepts_the_menu_and_cli_forms() {
        assert_eq!(parse_duration_minutes("30m"), Some(30));
        assert_eq!(parse_duration_minutes("90"), Some(90));
        assert_eq!(parse_duration_minutes("1h"), Some(60));
        assert_eq!(parse_duration_minutes("1h30"), Some(90));
        assert_eq!(parse_duration_minutes("1H30m"), Some(90));
        assert_eq!(parse_duration_minutes("2.5h"), Some(150));
        assert_eq!(parse_duration_minutes("45min"), Some(45));
        assert_eq!(parse_duration_minutes("17h"), Some(17 * 60));
        assert_eq!(parse_duration_minutes("20 heures"), Some(20 * 60));
        assert_eq!(parse_duration_minutes("17 Hours 30"), Some(17 * 60 + 30));
        assert_eq!(parse_duration_minutes("45 minutes"), Some(45));
        assert_eq!(parse_duration_minutes(""), None);
        assert_eq!(parse_duration_minutes("0m"), None);
        assert_eq!(parse_duration_minutes("-1h"), None);
        assert_eq!(parse_duration_minutes("soon"), None);
    }

    #[test]
    fn parse_clock_time_accepts_the_menu_and_cli_forms() {
        assert_eq!(parse_clock_time("02:00"), Some(2 * 60));
        assert_eq!(parse_clock_time("2"), Some(2 * 60));
        assert_eq!(parse_clock_time("2h"), Some(2 * 60));
        assert_eq!(parse_clock_time("23h30"), Some(23 * 60 + 30));
        assert_eq!(parse_clock_time(" 23:30 "), Some(23 * 60 + 30));
        assert_eq!(parse_clock_time("00:00"), Some(0));
        assert_eq!(parse_clock_time("1am"), Some(60));
        assert_eq!(parse_clock_time("11:30 PM"), Some(23 * 60 + 30));
        assert_eq!(parse_clock_time("12am"), Some(0));
        assert_eq!(parse_clock_time("12pm"), Some(12 * 60));
        assert_eq!(parse_clock_time("24:00"), None);
        assert_eq!(parse_clock_time("2:60"), None);
        assert_eq!(parse_clock_time("13pm"), None);
        assert_eq!(parse_clock_time("midnight"), None);
        assert_eq!(parse_clock_time(""), None);
        assert_eq!(format_clock_time(2 * 60 + 5), "02:05");
    }

    #[test]
    fn last_daily_occurrence_is_the_latest_one_not_after_now() {
        let now = unix_now();
        for minutes in [0, 2 * 60, 12 * 60 + 30, 23 * 60 + 59] {
            let occurrence = last_daily_occurrence(minutes, now).unwrap();
            assert!(occurrence <= now);
            // Within a day, give or take a DST hour
            assert!(now - occurrence < 25 * 3600);
            let mut local: libc::tm = unsafe { std::mem::zeroed() };
            let occurrence_t = occurrence as libc::time_t;
            unsafe { libc::localtime_r(&occurrence_t, &mut local) };
            assert_eq!((local.tm_hour * 60 + local.tm_min) as u32, minutes);
            assert_eq!(local.tm_sec, 0);
        }
        // Exactly at the time, it is today's
        let today = last_daily_occurrence(2 * 60, now).unwrap();
        assert_eq!(last_daily_occurrence(2 * 60, today), Some(today));
        assert!(last_daily_occurrence(2 * 60, today - 1).unwrap() < today);
    }

    #[test]
    fn bedtime_sleeps_once_per_night_and_only_when_nobody_is_there() {
        let bedtime = 1_800_000_000;
        let awake_since = Some(bedtime - 3600);
        let nobody = || true;
        let someone = || false;
        // Awake through the bedtime, nobody there: sleep
        assert_eq!(bedtime_action(bedtime, Some(bedtime - 10), awake_since, nobody), BedtimeAction::SleepNow);
        // Someone still at the Mac: wait for them to leave
        assert_eq!(bedtime_action(bedtime, Some(bedtime - 10), awake_since, someone), BedtimeAction::Wait);
        // Already slept for it, or set after it (2:00 set in the afternoon)
        assert_eq!(bedtime_action(bedtime, Some(bedtime + 60), awake_since, nobody), BedtimeAction::Wait);
        // Asleep at the bedtime and opened in the morning: done, no sleep
        // at the first coffee break
        assert_eq!(bedtime_action(bedtime, None, Some(bedtime + 6 * 3600), someone), BedtimeAction::AlreadySlept);
        // Hand-edited settings without done_at still work
        assert_eq!(bedtime_action(bedtime, None, awake_since, nobody), BedtimeAction::SleepNow);
        // A done night never asks who is there (pmset spawn)
        assert_eq!(
            bedtime_action(bedtime, Some(bedtime), awake_since, || panic!("checked presence")),
            BedtimeAction::Wait
        );
    }

    #[test]
    fn battery_is_low_only_on_battery_at_or_below_the_threshold() {
        let on_battery = BatteryState { percent: 9, on_battery: true };
        assert!(on_battery.is_low(10));
        assert!(on_battery.is_low(9));
        assert!(!on_battery.is_low(5));
        let charging = BatteryState { percent: 9, on_battery: false };
        assert!(!charging.is_low(50));
    }

    /// IOKit readings agree with what pmset prints on this Mac.
    #[test]
    fn power_readings_match_pmset() {
        let pmset = |args: &[&str]| {
            String::from_utf8_lossy(&Command::new("pmset").args(args).output().unwrap().stdout)
                .into_owned()
        };
        let batt = pmset(&["-g", "batt"]);
        let pmset_percent = batt
            .lines()
            .find(|line| line.contains("InternalBattery"))
            .and_then(|line| line.split_once('%'))
            .and_then(|(before, _)| before.rsplit(|c: char| !c.is_ascii_digit()).next())
            .and_then(|digits| digits.parse::<u8>().ok());
        let battery = read_battery();
        assert_eq!(battery.map(|battery| battery.percent), pmset_percent);
        if let Some(battery) = battery {
            assert_eq!(battery.on_battery, batt.contains("'Battery Power'"));
        }

        let therm = pmset(&["-g", "therm"]);
        if therm.contains("No thermal warning level") && therm.contains("No CPU power status") {
            assert!(!check_thermal_warning());
        }
        assert!(last_wake_or_boot().is_some_and(|wake| wake <= unix_now()));
    }

    #[test]
    fn parse_procargs_reads_argv_after_the_executable_path() {
        let mut buffer = 3i32.to_ne_bytes().to_vec();
        buffer.extend_from_slice(b"/Users/x/Library/Application Support/claude\0\0\0\0");
        buffer.extend_from_slice(b"/Users/x/Library/Application Support/claude\0--resume\0abc\0");
        buffer.extend_from_slice(b"HOME=/Users/x\0");
        assert_eq!(
            parse_procargs(&buffer),
            Some(vec![
                "/Users/x/Library/Application Support/claude".to_string(),
                "--resume".to_string(),
                "abc".to_string(),
            ])
        );
        assert_eq!(parse_procargs(&[1, 0]), None);
        // The environment follows the arguments; an argument that looks like
        // a variable is not one.
        let mut buffer = 2i32.to_ne_bytes().to_vec();
        buffer.extend_from_slice(b"/usr/local/bin/claude\0\0\0");
        buffer.extend_from_slice(b"claude\0CLAUDE_CONFIG_DIR=/argument\0");
        buffer.extend_from_slice(b"HOME=/Users/x\0CLAUDE_CONFIG_DIR=/Users/x/.claude-work\0\0\0");
        assert_eq!(
            parse_procargs_variable(&buffer, "CLAUDE_CONFIG_DIR").as_deref(),
            Some("/Users/x/.claude-work")
        );
        assert_eq!(parse_procargs_variable(&buffer, "SHELL"), None);
    }

    /// The environment the process started with (macOS hides it for Apple's
    /// own binaries, like /bin/sleep, but not for others like this test or
    /// Claude Code). No test changes PATH.
    #[test]
    fn this_process_environment_reads_back() {
        assert_eq!(
            read_environment_variable(std::process::id(), "PATH"),
            std::env::var("PATH").ok()
        );
    }

    #[test]
    fn sessions_are_listed_by_project_with_their_names() {
        let agent = |pid: u32, project: &str, name: Option<&str>, profile: &str, state: AgentState| AgentListItem {
            pid,
            kind: "Claude Code".to_string(),
            project: project.to_string(),
            branch: "main".to_string(),
            cwd: String::new(),
            state,
            name: name.map(str::to_string),
            profile: Some(profile.to_string()),
            age_secs: None,
            attention_reason: None,
            resume_note: None,
            tasks: Vec::new(),
        };
        let agents = vec![
            agent(3, "nova-studio", Some("seo"), "work", AgentState::Idle),
            agent(1, "acme-backend", Some("dev"), "default", AgentState::Working),
            agent(2, "nova-studio", Some("dev"), "work", AgentState::Attention),
        ];
        let profiles = vec![
            ProfileSummary { name: "default".into(), dir: "~/.claude".into(), account: Some("me@example.com".into()), sessions: 1 },
            ProfileSummary { name: "work".into(), dir: "~/.claude-work".into(), account: None, sessions: 2 },
        ];
        let text = format_sessions(&agents, &profiles);
        assert!(text.contains("default  me@example.com  ·  1 session  ·  ~/.claude"), "{text}");
        assert!(text.contains("work     not logged in with an account  ·  2 sessions"), "{text}");
        let acme = text.find("acme-backend\n").unwrap();
        let nova = text.find("nova-studio\n").unwrap();
        let waiting = text.find("dev  needs you").unwrap();
        let idle = text.find("seo  idle").unwrap();
        assert!(acme < nova && nova < waiting && waiting < idle, "{text}");
        assert!(text.contains("work     ·  main  ·  pid 2"), "{text}");
    }

    /// argv[0] stays whole even with spaces (ps cut it at 16 characters).
    #[test]
    fn process_table_keeps_argv0_whole() {
        use std::os::unix::process::CommandExt;
        let mut child = Command::new("/bin/sleep")
            .arg0("/Users/x/Library/Application Support/Fancy/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        // The arguments are in place once exec has run
        let mut process = None;
        for _ in 0..50 {
            process = ProcessReader::new().read(child.id());
            if process.as_ref().is_some_and(|p| p.args.ends_with(" 30")) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        let process = process.unwrap();
        assert_eq!(process.arg0, "/Users/x/Library/Application Support/Fancy/sleep");
        assert_eq!(
            process_tokens(&process),
            vec!["/Users/x/Library/Application Support/Fancy/sleep", "30"]
        );
        assert_eq!(process.ppid, std::process::id());

        let table = load_process_table();
        let own = table
            .iter()
            .find(|process| process.pid == std::process::id())
            .unwrap();
        assert_eq!(own.ppid, std::os::unix::process::parent_id());
        assert_eq!(own.arg0, std::env::args().next().unwrap());
        assert!(process_cpu_percent(std::process::id()).is_some_and(|cpu| cpu >= 0.0));
        assert_eq!(process_cpu_percent(u32::MAX >> 1), None);
    }

    #[test]
    fn claude_is_recognized_by_its_whole_argv0() {
        // Claude Desktop runs its own copy from Application Support
        let desktop = "/Users/x/Library/Application Support/Claude/claude-code/2.1.308/a93ded4b1b47/claude.app/Contents/MacOS/claude";
        let process = ProcessInfo {
            pid: 42,
            ppid: 1,
            arg0: desktop.to_string(),
            args: format!("{} --output-format stream-json", desktop),
        };
        assert_eq!(classify_agent_process(&process), Some(AgentKind::Claude));

        // Claude Code's binary runs its bundled ugrep under that name
        let ugrep = ProcessInfo {
            pid: 43,
            ppid: 1,
            arg0: "ugrep".to_string(),
            args: "ugrep -G --ignore-files --hidden -I -E FAIL|passed".to_string(),
        };
        assert_eq!(classify_agent_process(&ugrep), None);

        let desktop_app = ProcessInfo {
            pid: 44,
            ppid: 1,
            arg0: "/Applications/Claude.app/Contents/MacOS/Claude".to_string(),
            args: "/Applications/Claude.app/Contents/MacOS/Claude".to_string(),
        };
        assert_eq!(classify_agent_process(&desktop_app), None);
    }

    #[test]
    fn classify_agent_process_ignores_the_chrome_native_host() {
        let process = ProcessInfo {
            pid: 42,
            ppid: 1,
            arg0: "/Users/x/.local/bin/claude".to_string(),
            args: "/Users/x/.local/bin/claude --chrome-native-host".to_string(),
        };

        assert_eq!(classify_agent_process(&process), None);
    }

    fn codex_process(args: &str) -> ProcessInfo {
        ProcessInfo {
            pid: 42,
            ppid: 1,
            arg0: args.split_whitespace().next().unwrap_or_default().to_string(),
            args: args.to_string(),
        }
    }

    #[test]
    fn classify_agent_process_ignores_codex_services() {
        for args in [
            "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex -c features.code_mode_host=true app-server --analytics-default-enabled",
            "/Users/x/.codex/packages/app-server-daemon/releases/0.160.1-aarch64-apple-darwin/bin/codex app-server --listen unix:// --managed-daemon",
            "/Users/x/.codex/packages/app-server-daemon/releases/0.160.1-aarch64-apple-darwin/bin/codex app-server daemon pid-update-loop",
            "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex exec-server --remote https://example.com/api",
        ] {
            assert_eq!(classify_agent_process(&codex_process(args)), None, "{args}");
        }
    }

    #[test]
    fn classify_agent_process_keeps_codex_sessions() {
        for args in [
            "/Users/x/.bun/install/global/node_modules/@openai/codex-darwin-arm64/vendor/aarch64-apple-darwin/bin/codex --yolo",
            "/usr/local/bin/codex -m gpt-5 resume --last",
            "/usr/local/bin/codex fix the app-server crash",
        ] {
            assert_eq!(
                classify_agent_process(&codex_process(args)),
                Some(AgentKind::Codex),
                "{args}"
            );
        }
    }

    #[test]
    fn busiest_pid_prefers_cpu_then_newest() {
        let cpu = HashMap::from([(10, 0.0), (20, 4.1), (30, 0.0)]);
        assert_eq!(busiest_pid(&[10, 20, 30], &cpu), Some(20));
        let idle = HashMap::from([(10, 0.0), (30, 0.0)]);
        assert_eq!(busiest_pid(&[10, 30], &idle), Some(30));
        assert_eq!(busiest_pid(&[], &idle), None);
    }

    #[test]
    fn codex_session_ids_are_safe_file_names() {
        assert!(is_codex_session_id("01a10d63-cfe8-7e72-826b-fcd1a3cffd4b"));
        assert!(!is_codex_session_id("../settings"));
        assert!(!is_codex_session_id(""));
    }

    #[test]
    fn classify_agent_process_ignores_unrelated_python() {
        let process = ProcessInfo {
            pid: 42,
            ppid: 1,
            arg0: "/usr/bin/python3".to_string(),
            args: "/usr/bin/python3 -m http.server".to_string(),
        };

        assert_eq!(classify_agent_process(&process), None);
    }

    #[test]
    fn hermes_profile_parser_supports_separate_and_equals_forms() {
        assert_eq!(
            hermes_profile_from_args(
                "/usr/bin/python3 -m hermes_cli.main --profile cleemo gateway run"
            )
            .as_deref(),
            Some("cleemo")
        );
        assert_eq!(
            hermes_profile_from_args("hermes --profile=personal-branding gateway run").as_deref(),
            Some("personal-branding")
        );
        assert_eq!(hermes_profile_from_args("hermes gateway run"), None);
    }

    #[test]
    fn hermes_project_uses_profile_and_names_default_gateway() {
        let profiled = hermes_process(
            "/usr/bin/python3 -m hermes_cli.main --profile agents-sleep-preventer gateway run",
        );
        let default = hermes_process("/usr/bin/python3 -m hermes_cli.main gateway run");

        assert_eq!(
            hermes_project_name(&profiled).as_deref(),
            Some("agents-sleep-preventer")
        );
        assert_eq!(hermes_project_name(&default).as_deref(), Some("default"));
    }

    #[test]
    fn process_cwd_reads_the_working_directory() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            get_process_cwd(std::process::id()).map(PathBuf::from),
            Some(cwd.clone())
        );
        assert_eq!(
            get_process_cwds(&[std::process::id(), u32::MAX >> 1]),
            HashMap::from([(std::process::id(), cwd.to_string_lossy().into_owned())])
        );
    }

    #[test]
    fn project_info_uses_git_root_and_head_branch() {
        let repo = unique_test_dir("project-info");
        let nested = repo.join("src/deep");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feature/menu\n").unwrap();

        let info = project_info_from_cwd(nested.to_str().unwrap());

        assert_eq!(info.project, path_display_name(&repo));
        assert_eq!(info.branch, "feature/menu");
        fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn agent_state_prioritizes_attention_over_working() {
        assert_eq!(agent_state(true, true), AgentState::Attention);
        assert_eq!(agent_state(false, true), AgentState::Working);
        assert_eq!(agent_state(false, false), AgentState::Idle);
    }

    #[test]
    fn claude_attention_status_recognizes_waiting_busy_and_idle() {
        assert_eq!(
            parse_claude_attention_status(r#"{"status":"waiting"}"#),
            Some(ClaudeAttentionStatus::Waiting)
        );
        assert_eq!(
            parse_claude_attention_status(r#"{"status":"attention"}"#),
            Some(ClaudeAttentionStatus::Waiting)
        );
        assert_eq!(
            parse_claude_attention_status(r#"{"status":"busy"}"#),
            Some(ClaudeAttentionStatus::NotWaiting)
        );
        assert_eq!(
            parse_claude_attention_status(r#"{"status":"idle"}"#),
            Some(ClaudeAttentionStatus::NotWaiting)
        );
        assert_eq!(
            parse_claude_attention_status(r#"{"status":"starting"}"#),
            None
        );
    }

    #[test]
    fn attention_reconciliation_preserves_fresh_hooks_and_expires_unknown_markers() {
        assert!(should_keep_attention_marker(
            ATTENTION_RECONCILE_GRACE_SECS,
            Some(ClaudeAttentionStatus::NotWaiting)
        ));
        assert!(!should_keep_attention_marker(
            ATTENTION_RECONCILE_GRACE_SECS + 1,
            Some(ClaudeAttentionStatus::NotWaiting)
        ));
        assert!(should_keep_attention_marker(
            ATTENTION_FALLBACK_EXPIRY_SECS - 1,
            None
        ));
        assert!(!should_keep_attention_marker(
            ATTENTION_FALLBACK_EXPIRY_SECS,
            None
        ));
        assert!(should_keep_attention_marker(
            ATTENTION_FALLBACK_EXPIRY_SECS * 2,
            Some(ClaudeAttentionStatus::Waiting)
        ));
    }

    #[test]
    fn claude_attention_status_reads_pid_session_file() {
        let home = unique_test_dir("claude-session");
        let sessions = home.join(".claude/sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(sessions.join("42.json"), r#"{"status":"waiting"}"#).unwrap();

        assert_eq!(
            claude_attention_status(&home, 42),
            Some(ClaudeAttentionStatus::Waiting)
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn claude_attention_status_reads_the_sessions_own_profile() {
        let home = unique_test_dir("claude-session-profile");
        fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        let evo = home.join(".claude-evo");
        fs::create_dir_all(evo.join("projects")).unwrap();
        fs::create_dir_all(evo.join("sessions")).unwrap();
        fs::write(evo.join("sessions/42.json"), r#"{"status":"idle"}"#).unwrap();

        assert_eq!(
            claude_attention_status(&home, 42),
            Some(ClaudeAttentionStatus::NotWaiting)
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn set_hermes_hooks_config_replaces_empty_hooks_map() {
        let updated = set_hermes_hooks_config(
            "hooks: {}\nmodel:\n  provider: openrouter\n",
            "/tmp/asp-sleep.sh",
        );

        assert!(updated.contains("hooks:\n  pre_llm_call:"));
        assert!(updated.contains("command: \"/tmp/asp-sleep.sh\""));
        assert!(updated.contains("model:\n  provider: openrouter"));
    }

    #[test]
    fn set_hermes_hooks_config_handles_commented_hooks_header() {
        let updated = set_hermes_hooks_config(
            "hooks: # shell integrations\n  pre_llm_call: [] # none yet\nmodel:\n  provider: openrouter\n",
            "/tmp/asp-sleep.sh",
        );

        assert_eq!(updated.matches("hooks:").count(), 1);
        assert_eq!(updated.matches("  pre_llm_call:").count(), 1);
        assert!(updated.contains("  pre_llm_call:\n    - command: \"/tmp/asp-sleep.sh\""));
        assert!(updated.contains("model:\n  provider: openrouter"));
    }

    #[test]
    fn set_hermes_hooks_config_replaces_commented_empty_hooks_map() {
        let updated = set_hermes_hooks_config(
            "hooks: {} # none configured\nmodel:\n  provider: openrouter\n",
            "/tmp/asp-sleep.sh",
        );

        assert_eq!(updated.matches("hooks:").count(), 1);
        assert!(updated.contains("hooks:\n  pre_llm_call:"));
        assert!(updated.contains("model:\n  provider: openrouter"));
    }

    #[test]
    fn set_hermes_hooks_config_is_idempotent() {
        let once = set_hermes_hooks_config("model:\n  provider: openrouter\n", "/tmp/asp-sleep.sh");
        let twice = set_hermes_hooks_config(&once, "/tmp/asp-sleep.sh");

        assert_eq!(
            twice.matches("/tmp/asp-sleep.sh").count(),
            once.matches("/tmp/asp-sleep.sh").count()
        );
    }

    #[test]
    fn set_hermes_hooks_config_merges_existing_events() {
        let updated = set_hermes_hooks_config(
            "model:\n  provider: openrouter\nhooks:\n  pre_llm_call:\n    - command: \"/tmp/existing.sh\"\n      timeout: 7\n  post_tool_call:\n    - command: \"/tmp/tool.sh\"\nsettings:\n  theme: dark\n",
            "/tmp/asp-sleep.sh",
        );

        assert_eq!(updated.matches("  pre_llm_call:").count(), 1);
        assert_eq!(updated.matches("  post_tool_call:").count(), 1);
        assert!(updated.contains("command: \"/tmp/existing.sh\""));
        assert!(updated.contains("command: \"/tmp/tool.sh\""));
        assert!(updated.contains("command: \"/tmp/asp-sleep.sh\""));
        assert!(updated.contains("settings:\n  theme: dark"));
    }

    #[test]
    fn set_hermes_hooks_config_handles_inline_empty_event() {
        let updated = set_hermes_hooks_config(
            "hooks:\n  pre_llm_call: []\n  post_llm_call: # keep comment\nsettings:\n  theme: dark\n",
            "/tmp/asp-sleep.sh",
        );

        assert_eq!(updated.matches("  pre_llm_call:").count(), 1);
        assert_eq!(updated.matches("  post_llm_call:").count(), 1);
        assert!(updated.contains("hooks:\n  pre_llm_call:\n    - command: \"/tmp/asp-sleep.sh\""));
        assert!(updated
            .contains("  post_llm_call: # keep comment\n    - command: \"/tmp/asp-sleep.sh\""));
    }

    #[test]
    fn remove_hermes_hooks_config_removes_only_asp_entries() {
        let config = "hooks:\n  pre_llm_call:\n    - command: \"/tmp/asp-sleep.sh\"\n      timeout: 5\n    - command: \"/tmp/existing.sh\"\n      timeout: 7\n  on_session_end:\n    - command: \"/tmp/asp-sleep.sh\"\n      timeout: 5\nmodel:\n  provider: openrouter\n";

        let updated = remove_hermes_hooks_config(config, "/tmp/asp-sleep.sh");

        assert!(!updated.contains("/tmp/asp-sleep.sh"));
        assert!(updated.contains("command: \"/tmp/existing.sh\""));
        assert!(updated.contains("model:\n  provider: openrouter"));
    }

    #[test]
    fn a_broken_command_link_still_counts_as_installed() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("asp");
        assert!(!installed(&link));
        std::os::unix::fs::symlink(dir.path().join("moved.app/asp"), &link).unwrap();
        assert!(!link.exists() && installed(&link));
    }

    #[test]
    fn hermes_hook_script_reads_hook_event_name() {
        let script = hermes_hook_script("/usr/local/bin/asp");

        assert!(script.contains("hook_event_name"));
        assert!(script.contains("on_session_end|on_session_finalize|on_session_reset"));
    }
}
