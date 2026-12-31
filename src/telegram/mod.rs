//! `asp telegram`: the owner talks with their coding agent sessions through
//! their own Telegram bot. See `bot.rs` for how messages find their session.

mod api;
mod bot;
mod codex;
mod media;
mod setup;
mod store;
mod text;
#[cfg(test)]
mod tests;

use anyhow::{bail, Context, Result};
pub(crate) use bot::Bot;
#[cfg(target_os = "macos")]
pub(crate) use codex::{hook_group as codex_hook_group, is_hook_group as is_codex_hook_group};
use bot::{say, Busy, Extras, Renewal};
pub(crate) use setup::system_prefers_french;
use clap::Subcommand;
use serde::Deserialize;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use store::{Fields, Store};

#[derive(Subcommand)]
pub enum TelegramCommand {
    /// Connect your own bot: token, first message, confirmation
    Setup,
    /// Register this session and tell the owner
    Start {
        /// Session name (default: the git repository or folder)
        #[arg(long)]
        session: Option<String>,
        /// Short name accepted in "name:" (repeatable)
        #[arg(long)]
        alias: Vec<String>,
        /// Announce it in the bound project group
        #[arg(long)]
        announce_group: bool,
    },
    /// Wait for the owner's messages (exit 0: messages, 3: none within
    /// --max, 4: already listening)
    Listen {
        #[arg(long)]
        session: Option<String>,
        /// Seconds to listen at most (0: until the next message)
        #[arg(long, default_value_t = 1800)]
        max: u64,
    },
    /// Send a message or a file
    Send {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        text: Option<String>,
        /// Read the message from this file
        #[arg(long)]
        file: Option<PathBuf>,
        /// A file to send (PDF, image…); --text or --file is its caption
        #[arg(long)]
        document: Option<PathBuf>,
        /// To the owner privately, even if the session has a group
        #[arg(long)]
        private: bool,
        /// In the project group's topic of this name (created if missing)
        #[arg(long, alias = "sujet")]
        topic: Option<String>,
        /// Buttons under the message, "Yes|No": a press comes back to the session as a message
        #[arg(long, alias = "boutons")]
        buttons: Option<String>,
        /// Rings even during the owner's night: only if it can't wait for
        /// the morning and nobody else can act
        #[arg(long)]
        urgent: bool,
    },
    /// Wait for the end of the owner's night (in the background), to write
    /// to them in the morning
    #[command(alias = "matin")]
    Morning,
    /// Download again the attachment of a received message that couldn't be
    /// downloaded ("[voice note not downloaded …]"); prints its line
    Fetch {
        /// The received message's id (the command is in its line)
        #[arg(long)]
        message: i64,
        /// The project group it was written in (default: the owner's chat)
        #[arg(long, allow_hyphen_values = true)]
        chat: Option<i64>,
    },
    /// Stop listening for this session
    Stop {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        announce_group: bool,
    },
    /// Project groups: a Telegram group bound to a session
    Group {
        #[command(subcommand)]
        command: GroupCommand,
    },
    /// Known sessions and their state
    Sessions,
    /// The last exchanges
    Read {
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Check the bot, listeners and groups
    Doctor,
    /// Read the relay (bot.json "relais") for every session of this machine,
    /// as a launchd or systemd service; --sync only tells it this machine's
    /// topics and groups
    Relay {
        #[arg(long)]
        sync: bool,
    },
    /// Install the /telegram skill in every Claude Code profile, and in
    /// Codex with the Stop hook it listens through
    Skill,
    /// Codex's Stop hook: while this Codex session listens on Telegram,
    /// waits for the owner's messages and hands them to Codex as its next
    /// prompt (reads the hook's JSON on stdin)
    Codex,
    /// The voice-note model: where it is, or (Linux) download it
    Voice,
    /// Transcribe one voice note and exit (the listener runs it as a child)
    #[command(hide = true)]
    Hear {
        file: PathBuf,
        #[arg(long)]
        model: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum GroupCommand {
    /// Bind a group to a session (run again to add members)
    Add {
        /// Group id (-100…)
        #[arg(long, allow_hyphen_values = true)]
        chat: i64,
        #[arg(long)]
        session: String,
        /// ID=Name of a member who is listened to (repeatable)
        #[arg(long)]
        member: Vec<String>,
        #[arg(long)]
        title: Option<String>,
        /// Rebind a group bound to another session (its members are forgotten)
        #[arg(long)]
        force: bool,
    },
    List,
    /// Forget a group, or only one of its members
    Remove {
        #[arg(long, allow_hyphen_values = true)]
        chat: i64,
        #[arg(long)]
        member: Option<i64>,
    },
}

/// `[telegram]` in config.toml: where the bot keeps its state and its token.
#[derive(Deserialize, Default)]
struct Settings {
    #[serde(default)]
    telegram: TelegramSettings,
}

#[derive(Deserialize, Default)]
pub(crate) struct TelegramSettings {
    data_dir: Option<String>,
    #[cfg(target_os = "macos")]
    keychain_service: Option<String>,
    /// This machine's token on the bot's relay, when it has one.
    #[cfg(target_os = "macos")]
    relay_keychain_service: Option<String>,
    /// Asked before each private message to the owner: `GET private_app/NAME`.
    private_app: Option<String>,
    /// A file of session names (`*`: all) whose private messages wait in the
    /// owner's app even when it does not answer, instead of going to
    /// Telegram, and of project group ids that never go there.
    private_app_only: Option<String>,
    /// Asked before each message into a project group: `GET group_app/ID`.
    group_app: Option<String>,
}

#[cfg(target_os = "macos")]
const DEFAULT_KEYCHAIN_SERVICE: &str = "agents-sleep-preventer-telegram";
#[cfg(target_os = "macos")]
const DEFAULT_RELAY_KEYCHAIN_SERVICE: &str = "agents-sleep-preventer-telegram-relay";
const SKILL: &str = include_str!("SKILL.md");
const SKILL_MARKER: &str = "Installed by Agent Session Pilot";

/// Installs the /telegram skill in every Claude Code profile. A telegram
/// skill the user wrote themselves is left alone. Returns (file, written).
pub fn install_skill(owner: &str, bot: &str) -> Vec<(PathBuf, bool)> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let text = SKILL.replace("{{OWNER}}", owner).replace("{{BOT}}", bot);
    let mut done = Vec::new();
    for profile in crate::claude_config_dirs(&home) {
        let file = profile.join("skills").join("telegram").join("SKILL.md");
        let theirs = std::fs::read_to_string(&file).is_ok_and(|current| !current.contains(SKILL_MARKER));
        let written = !theirs
            && std::fs::create_dir_all(file.parent().unwrap_or(&profile)).is_ok()
            && std::fs::write(&file, &text).is_ok();
        done.push((file, written));
    }
    done
}

fn app_support() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("AgentsSleepPreventer")
}

/// config.toml, or the file `ASP_CONFIG` names.
pub fn config_file() -> PathBuf {
    std::env::var_os("ASP_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| app_support().join("config.toml"))
}

fn expand(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

fn settings() -> Result<TelegramSettings> {
    let file = config_file();
    match std::fs::read_to_string(&file) {
        Ok(text) => Ok(toml::from_str::<Settings>(&text)
            .with_context(|| format!("{}", file.display()))?
            .telegram),
        Err(_) => Ok(TelegramSettings::default()),
    }
}

fn data_dir(settings: &TelegramSettings) -> PathBuf {
    settings
        .data_dir
        .as_deref()
        .map(expand)
        .unwrap_or_else(|| app_support().join("telegram"))
}

#[cfg(target_os = "macos")]
fn keychain_service(settings: &TelegramSettings) -> String {
    settings
        .keychain_service
        .clone()
        .unwrap_or_else(|| DEFAULT_KEYCHAIN_SERVICE.to_string())
}

/// The bot's token: in the Keychain on macOS, in `<data_dir>/token`
/// (mode 0600) on Linux.
#[cfg(target_os = "macos")]
fn token(settings: &TelegramSettings) -> Result<String> {
    let service = keychain_service(settings);
    let output = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", &service, "-w"])
        .output()
        .context("security")?;
    let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || token.is_empty() {
        bail!("No bot token in the Keychain (service {service}): run `asp telegram setup`");
    }
    Ok(token)
}

#[cfg(target_os = "linux")]
fn token(settings: &TelegramSettings) -> Result<String> {
    let file = data_dir(settings).join("token");
    let token = std::fs::read_to_string(&file).unwrap_or_default().trim().to_string();
    if token.is_empty() {
        bail!("No bot token in {}: run `asp telegram setup`", file.display());
    }
    Ok(token)
}

/// Reads this machine's relay token (Keychain on macOS, `<data_dir>/relay-token`
/// with mode 0600 on Linux) when the relay is first called.
#[cfg(target_os = "macos")]
fn relay_token_reader(settings: &TelegramSettings) -> Box<dyn Fn() -> Result<String>> {
    let service = settings
        .relay_keychain_service
        .clone()
        .unwrap_or_else(|| DEFAULT_RELAY_KEYCHAIN_SERVICE.to_string());
    Box::new(move || {
        let output = Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", &service, "-w"])
            .output()
            .context("security")?;
        let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !output.status.success() || token.is_empty() {
            bail!("No relay token in the Keychain (service {service}; [telegram] relay_keychain_service in config.toml)");
        }
        Ok(token)
    })
}

#[cfg(target_os = "linux")]
fn relay_token_reader(settings: &TelegramSettings) -> Box<dyn Fn() -> Result<String>> {
    use std::os::unix::fs::PermissionsExt;
    let file = data_dir(settings).join("relay-token");
    Box::new(move || {
        let mode = std::fs::metadata(&file)
            .with_context(|| format!("No relay token: {}", file.display()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            bail!("{} is readable by others: chmod 600 {}", file.display(), file.display());
        }
        let token = std::fs::read_to_string(&file)?.trim().to_string();
        if token.is_empty() {
            bail!("No relay token in {}", file.display());
        }
        Ok(token)
    })
}

/// A running listener: its pid and session.
type Listener = (u32, String);

/// When a file was last written (0 if unknown).
fn modified_at(file: &Path) -> f64 {
    std::fs::metadata(file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |m| m.as_secs_f64())
}

/// `asp telegram listen` processes running a build older than the installed
/// binary, and listeners of the Python sync-telegram still running. A
/// listener's build is the one written in its session (`listener_build`);
/// one that wrote none runs the build it was started with.
fn running_listeners(code: &Path, build_of: &dyn Fn(u32, &str) -> Option<f64>) -> (Vec<Listener>, Vec<Listener>) {
    let built = modified_at(code);
    let Ok(output) = Command::new("/bin/ps")
        .args(["-axo", "pid=,etime=,command="])
        .output()
    else {
        return (Vec::new(), Vec::new());
    };
    let session_of = |command: &str| {
        let mut words = command.split_whitespace();
        while let Some(word) = words.next() {
            if word == "--session" {
                return words.next().unwrap_or("?").to_string();
            }
            if let Some(name) = word.strip_prefix("--session=") {
                return name.to_string();
            }
        }
        "?".to_string()
    };
    let at = store::now();
    let (mut old, mut python) = (Vec::new(), Vec::new());
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid), Some(elapsed)) = (parts.next(), parts.next()) else {
            continue;
        };
        let command = parts.collect::<Vec<_>>().join(" ");
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        if command.contains("sync_telegram.cli bot listen") {
            python.push((pid, session_of(&command)));
        } else if program_name(&command) == "asp" && command.contains(" telegram listen") {
            if let Some(seconds) = elapsed_seconds(elapsed) {
                let session = session_of(&command);
                if build_of(pid, &session).unwrap_or(at - seconds) < built {
                    old.push((pid, session));
                }
            }
        }
    }
    (old, python)
}

/// The build a session's listener said it runs, if that listener is `pid`
/// (a listener that carried on in a new build kept its pid).
fn listener_build(store: &Store, pid: u32, session: &str) -> Option<f64> {
    let data = store.read_object(&store.path(&["sessions", &format!("{session}.json")]))?;
    let listener = data.object("listener")?;
    (listener.int("pid") == Some(i64::from(pid))).then(|| listener.float("built"))
}

/// The asp binary a listener runs, to notice an update replacing it.
struct Build {
    path: PathBuf,
    identity: Option<FileIdentity>,
    built: f64,
    /// Another binary found at `path`, and since when.
    found: Cell<Option<(FileIdentity, Instant)>>,
    settle: Duration,
}

/// Device, inode and modification time (seconds, nanoseconds).
type FileIdentity = (u64, u64, i64, i64);

impl Build {
    /// Another binary must stand at the path this long: an update is done
    /// copying files by then.
    const SETTLE: Duration = Duration::from_secs(30);

    fn running() -> Self {
        Self::at(std::env::current_exe().unwrap_or_default(), Self::SETTLE)
    }

    fn at(path: PathBuf, settle: Duration) -> Self {
        Self {
            identity: file_identity(&path),
            built: modified_at(&path),
            path,
            found: Cell::new(None),
            settle,
        }
    }

    /// True once another executable has stood at the build's path for
    /// `settle`.
    fn replaced(&self) -> bool {
        let Some(identity) = self.identity else {
            return false;
        };
        let other = file_identity(&self.path).filter(|found| *found != identity);
        match (other, self.found.get()) {
            (Some(other), Some((found, since))) if other == found => since.elapsed() >= self.settle,
            _ => {
                self.found.set(other.map(|other| (other, Instant::now())));
                false
            }
        }
    }
}

fn file_identity(file: &Path) -> Option<FileIdentity> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = std::fs::metadata(file).ok()?;
    (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .then(|| (metadata.dev(), metadata.ino(), metadata.mtime(), metadata.mtime_nsec()))
}

/// Whether `output` is a file nobody can open any more: macOS deletes what
/// stayed untouched in /tmp for about four days, and Claude Code keeps the
/// output of its background tasks there. A message printed to it is lost.
fn deleted(output: impl std::os::fd::AsFd) -> bool {
    use std::os::unix::fs::MetadataExt;
    let file = output.as_fd().try_clone_to_owned().map(std::fs::File::from);
    file.and_then(|file| file.metadata()).is_ok_and(|metadata| metadata.is_file() && metadata.nlink() == 0)
}

/// Turns this listener into the same listen run by `program`, the new
/// build: same pid and output, so the session waiting on it sees nothing.
/// Returns only if that fails.
fn carry_on(program: &Path, name: &str, left: u64) -> std::io::Error {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    let _ = std::io::stdout().flush();
    Command::new(program)
        .args(["telegram", "listen", "--session", name, "--max", &left.to_string()])
        .exec()
}

/// The program a `ps` command line runs: "asp" for `/usr/local/bin/asp …`,
/// "zsh" for the shell a background task wraps a listener in.
fn program_name(command: &str) -> &str {
    command
        .split_whitespace()
        .next()
        .and_then(|program| Path::new(program).file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("")
}

/// "[[dd-]hh:]mm:ss" (ps etime) in seconds.
fn elapsed_seconds(text: &str) -> Option<f64> {
    let (days, rest) = match text.split_once('-') {
        Some((days, rest)) => (days.parse::<f64>().ok()?, rest),
        None => (0.0, text),
    };
    let mut seconds = 0.0;
    for part in rest.split(':') {
        seconds = seconds * 60.0 + part.parse::<f64>().ok()?;
    }
    Some(seconds + days * 86400.0)
}

fn open_bot() -> Result<Bot> {
    let settings = settings()?;
    let store = Store::new(data_dir(&settings));
    let tg = api::HttpTelegram::new(token(&settings)?);
    let relay = api::HttpRelay::new(relay_token_reader(&settings));
    let code = std::env::current_exe().unwrap_or_default();
    let sessions = Store::new(data_dir(&settings));
    let mut bot = Bot::new(
        store,
        Box::new(tg),
        Box::new(relay),
        Box::new(move || running_listeners(&code, &|pid, session| listener_build(&sessions, pid, session)).0),
    );
    bot.private_app = settings.private_app;
    bot.private_app_only = settings.private_app_only.as_deref().map(expand);
    bot.group_app = settings.group_app;
    Ok(bot)
}

/// The given name, else the git repository's, else the folder's.
fn session_name(given: Option<&str>) -> Result<String> {
    let name = match given {
        Some(name) => name.to_string(),
        None => {
            let folder = std::env::current_dir().unwrap_or_default();
            Command::new("git")
                .arg("-C")
                .arg(&folder)
                .args(["rev-parse", "--show-toplevel"])
                .output()
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| {
                    let top = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    Path::new(&top).file_name().map(|n| n.to_string_lossy().into_owned())
                })
                .or_else(|| folder.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_default()
        }
    };
    let normal = text::normal(&name);
    if normal.is_empty() {
        bail!("Unreadable session name: {name:?} (give it with --session)");
    }
    Ok(normal)
}

/// Voice notes use the Parakeet model of ASP's dictation.
#[cfg(target_os = "macos")]
fn voice_model() -> Result<()> {
    match crate::dictation::parakeet_model_dir() {
        Some(dir) => println!("Voice notes are transcribed with {}", dir.display()),
        None => println!("Pick Parakeet in ASP's dictation settings (Settings → Dictation): voice notes use it too."),
    }
    Ok(())
}

/// Downloads the Parakeet model (about 640 MB) when missing.
#[cfg(target_os = "linux")]
pub(crate) fn voice_model() -> Result<()> {
    if let Some(dir) = crate::voice::parakeet_model_dir() {
        println!("Voice notes are transcribed with {}", dir.display());
        return Ok(());
    }
    println!("Downloading the Parakeet model (about 640 MB)…");
    let dir = crate::voice::download_parakeet()?;
    println!("Voice notes are transcribed with {} (ffmpeg decodes them: sudo apt install ffmpeg)", dir.display());
    Ok(())
}

/// The configured bot, once `asp telegram setup` is done.
pub(crate) fn configured_bot() -> Option<Bot> {
    open_bot().ok().filter(|bot| bot.config().is_ok())
}

/// The language the owner reads: the bot's when it is set up, else the Mac's.
pub(crate) fn owner_prefers_french() -> bool {
    settings()
        .ok()
        .map(|settings| Store::new(data_dir(&settings)))
        .and_then(|store| store.read_object(&store.path(&["bot.json"])))
        .and_then(|bot| bot.text("language").map(|language| language == "fr"))
        .unwrap_or_else(system_prefers_french)
}

/// Runs a telegram command; returns the process exit code.
pub fn run(command: TelegramCommand) -> i32 {
    match execute(command) {
        Ok(code) => code,
        Err(error) => {
            if let Some(busy) = error.downcast_ref::<Busy>() {
                eprintln!("asp telegram: {busy}");
                return 4;
            }
            eprintln!("asp telegram: {error:#}");
            2
        }
    }
}

/// The received entries as the session reads them.
fn heard(bot: &Bot, name: &str, received: &[store::Object]) -> Vec<String> {
    let bound = bot.group_of(name).is_some();
    received
        .iter()
        .map(|entry| {
            // A session bound to a group: what doesn't come from it is
            // marked [privé] (answer with --private).
            let origin = match entry.text("group") {
                Some(_) => format!("[{}] ", bot.place(entry)),
                None if bound => say!(bot, "[privé] ", "[private] "),
                None => String::new(),
            };
            let speaker = bot.speaker(entry);
            let when = text::day_and_time(entry.float("at"));
            let said = entry.text("text").unwrap_or("");
            say!(bot, "[{when}] {origin}{speaker} : {said}", "[{when}] {origin}{speaker}: {said}")
        })
        .collect()
}

/// Codex's Stop hook never fails the turn: a problem goes to stderr.
fn codex_stop() -> i32 {
    let mut input = String::new();
    if std::io::Read::read_to_string(&mut std::io::stdin(), &mut input).is_err() {
        return 0;
    }
    let bot = match open_bot() {
        Ok(bot) => bot,
        Err(error) => {
            eprintln!("asp telegram codex: {error:#}");
            return 0;
        }
    };
    if let Some(answer) = codex::on_stop(&bot, &input, codex::WAIT, |name, received| heard(&bot, name, received)) {
        println!("{answer}");
    }
    0
}

/// Binds this Codex session to `name` and says what is left to do.
fn codex_start(bot: &Bot, thread: &str, name: &str) -> Result<String> {
    codex::bind(&bot.store, thread, name)?;
    let Some(home) = codex::home() else {
        bail!("~/.codex not found");
    };
    Ok(match codex::install_hook(&home)? {
        codex::Hook::Trusted => say!(
            bot,
            "Codex : rien à lancer en tâche de fond. Termine ton tour : le hook Stop de Codex (asp telegram codex) écoute et te rend ses messages.",
            "Codex: nothing to run in the background. End your turn: Codex's Stop hook (asp telegram codex) listens and hands you the messages."
        ),
        codex::Hook::Added | codex::Hook::Untrusted => say!(
            bot,
            "Codex ne fait pas encore confiance au hook qui écoute (asp telegram codex, ajouté à ~/.codex/hooks.json) : rien n’écoute tant qu’il n’est pas approuvé. Dis-le à l’utilisateur en une ligne : taper /hooks dans Codex, faire confiance au hook « asp telegram codex », puis relancer $telegram.",
            "Codex doesn't trust the listening hook yet (asp telegram codex, added to ~/.codex/hooks.json): nothing listens until it is approved. Tell the user in one line: type /hooks in Codex, trust the \"asp telegram codex\" hook, then $telegram again."
        ),
    })
}

fn execute(command: TelegramCommand) -> Result<i32> {
    match &command {
        TelegramCommand::Setup => {
            let settings = settings()?;
            return setup::run(&settings).map(|()| 0);
        }
        TelegramCommand::Hear { file, model } => return Ok(media::hear_once(file, model.as_deref())),
        TelegramCommand::Codex => return Ok(codex_stop()),
        _ => {}
    }
    let bot = open_bot()?;
    let owner = bot.owner();
    match command {
        TelegramCommand::Setup | TelegramCommand::Hear { .. } | TelegramCommand::Codex => unreachable!(),
        TelegramCommand::Start { session, alias, announce_group } => {
            let name = session_name(session.as_deref())?;
            bot.start(&name, &alias, announce_group)?;
            let told = match bot.group_of(&name) {
                Some((_, group)) if announce_group => {
                    let title = group.text("title").unwrap_or("").to_string();
                    say!(bot, "dans le groupe « {title} »", "in the group \"{title}\"")
                }
                _ => say!(bot, "à {owner}", "to {owner}"),
            };
            if let Some(thread) = codex::thread() {
                let next = codex_start(&bot, &thread, &name)?;
                println!("{}", say!(
                    bot,
                    "Session « {name} » annoncée {told}.\n{next}\nRéponse : asp telegram send --session {name} --text \"…\"",
                    "Session \"{name}\" announced {told}.\n{next}\nAnswer: asp telegram send --session {name} --text \"…\""
                ));
                return Ok(0);
            }
            println!("{}", say!(
                bot,
                "Session « {name} » annoncée {told}.\nÉcoute (en tâche de fond) : asp telegram listen --session {name} --max 0\nRéponse : asp telegram send --session {name} --text \"…\"",
                "Session \"{name}\" announced {told}.\nListen (in the background): asp telegram listen --session {name} --max 0\nAnswer: asp telegram send --session {name} --text \"…\""
            ));
            Ok(0)
        }
        TelegramCommand::Listen { session, max } => {
            let name = session_name(session.as_deref())?;
            let build = Build::running();
            let unheard = || deleted(std::io::stdout());
            let renewal = Renewal { built: build.built, replaced: &|| build.replaced(), unheard: &unheard };
            let (received, ignored) = match bot.listen_renewing(&name, max, Some(&renewal))? {
                (_, _, Some(left)) => {
                    let error = carry_on(&build.path, &name, left);
                    eprintln!("asp: {error}");
                    // The new build can't run: this one listens on.
                    let stay = Renewal { replaced: &|| false, ..renewal };
                    let (received, ignored, _) = bot.listen_renewing(&name, left, Some(&stay))?;
                    (received, ignored)
                }
                (received, ignored, None) => (received, ignored),
            };
            if ignored > 0 {
                println!("{}", say!(bot, "({ignored} message(s) d’un autre compte ignoré(s))", "({ignored} message(s) from another account ignored)"));
            }
            for line in heard(&bot, &name, &received) {
                println!("{line}");
            }
            Ok(if received.is_empty() { 3 } else { 0 })
        }
        TelegramCommand::Send { session, text: message, file, document, private, topic, buttons, urgent } => {
            let name = session_name(session.as_deref())?;
            let message = match file {
                Some(file) => Some(std::fs::read_to_string(&file).with_context(|| file.display().to_string())?),
                None => message,
            };
            let topic = topic
                .map(|topic| topic.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|topic| !topic.is_empty());
            let buttons: Vec<String> = buttons
                .unwrap_or_default()
                .split('|')
                .filter(|label| !label.trim().is_empty())
                .map(str::to_string)
                .collect();
            let extras = Extras { topic: topic.as_deref(), buttons: &buttons, urgent };
            let bound = if private { None } else { bot.group_of(&name) };
            // The owner sleeps: no sound, and the session is told.
            let sleeping = bound.is_none() && !urgent && bot.asleep(Some(&name), store::now());
            let place = match (bound, &topic) {
                (Some((_, group)), Some(topic)) => {
                    let title = group.text("title").unwrap_or("").to_string();
                    say!(bot, "dans le groupe « {title} », sujet « {topic} »", "in the group \"{title}\", topic \"{topic}\"")
                }
                (Some((_, group)), None) => {
                    let title = group.text("title").unwrap_or("").to_string();
                    say!(bot, "dans le groupe « {title} »", "in the group \"{title}\"")
                }
                _ => say!(bot, "à {owner}", "to {owner}"),
            };
            if let Some(document) = document {
                bot.send_document(&document, &name, message.as_deref().unwrap_or(""), private, extras)?;
                let shown = document.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                println!("{}", say!(bot, "Fichier envoyé {place} ({name}) : {shown}", "File sent {place} ({name}): {shown}"));
            } else {
                let Some(message) = message.filter(|m| !m.trim().is_empty()) else {
                    bail!(say!(bot, "Rien à envoyer : --text ou --file", "Nothing to send: --text or --file"));
                };
                let count = bot.send_with(&message, &name, private, extras)?.len();
                println!("{}", say!(bot, "Envoyé {place} ({name}) : {count} message(s).", "Sent {place} ({name}): {count} message(s)."));
            }
            if sleeping {
                println!("{}", bot.night_note(store::now()));
            }
            Ok(0)
        }
        TelegramCommand::Morning => {
            let waited = bot.morning(std::time::Duration::from_secs(30));
            let at = store::now();
            let time = text::stamp(at, at);
            let state = if waited >= 1.0 {
                say!(bot, "la nuit de {owner} est finie.", "{owner}'s night is over.")
            } else {
                say!(bot, "ce n’est pas la nuit de {owner}.", "it isn't {owner}'s night.")
            };
            println!(
                "{}",
                say!(
                    bot,
                    "Il est {time} : {state} Écris à {owner} un seul message : ce que tu as fait cette nuit, puis les questions qui attendaient.",
                    "It is {time}: {state} Write {owner} a single message: what you did during the night, then the questions that were waiting."
                )
            );
            Ok(0)
        }
        TelegramCommand::Fetch { message, chat } => {
            println!("{}", bot.refetch(message, chat)?);
            Ok(0)
        }
        TelegramCommand::Stop { session, announce_group } => {
            let name = session_name(session.as_deref())?;
            bot.stop(&name, announce_group)?;
            codex::unbind(&bot.store, &name);
            println!("{}", say!(bot, "Session « {name} » arrêtée (arrêter aussi sa tâche d’écoute).", "Session \"{name}\" stopped (stop its listening task too)."));
            Ok(0)
        }
        TelegramCommand::Voice => {
            voice_model()?;
            Ok(0)
        }
        TelegramCommand::Skill => {
            let username = bot.bot_username();
            let mut done = install_skill(&owner, &username);
            if let Some(home) = codex::home() {
                let text = codex::skill(SKILL).replace("{{OWNER}}", &owner).replace("{{BOT}}", &username);
                done.push(codex::install_skill(&home, &text));
                let hook = match codex::install_hook(&home)? {
                    codex::Hook::Trusted => say!(bot, "approuvé", "trusted"),
                    _ => say!(bot, "à approuver dans Codex : /hooks", "to approve in Codex: /hooks"),
                };
                println!("{}", say!(bot, "Hook Codex (asp telegram codex) : {hook}", "Codex hook (asp telegram codex): {hook}"));
            }
            for (file, written) in done {
                let shown = file.display();
                if written {
                    println!("{}", say!(bot, "Skill installé : {shown}", "Skill installed: {shown}"));
                } else {
                    println!("{}", say!(bot, "Laissé tel quel (skill à toi) : {shown}", "Left as is (your own skill): {shown}"));
                }
            }
            Ok(0)
        }
        TelegramCommand::Group { command } => group(&bot, command),
        TelegramCommand::Sessions => {
            sessions(&bot);
            Ok(0)
        }
        TelegramCommand::Read { session, limit } => {
            let name = session.as_deref().map(|s| session_name(Some(s))).transpose()?;
            read(&bot, name.as_deref(), limit);
            Ok(0)
        }
        TelegramCommand::Relay { sync: true } => {
            let done = bot.relay_sync();
            println!("{}", if done {
                say!(bot, "Relais à jour.", "Relay up to date.")
            } else {
                say!(bot, "Relais non configuré ou injoignable.", "Relay not configured or unreachable.")
            });
            Ok(if done { 0 } else { 2 })
        }
        TelegramCommand::Relay { sync: false } => {
            bot.relay_for_machine()?;
            Ok(0)
        }
        TelegramCommand::Doctor => {
            for line in bot.doctor()? {
                println!("{line}");
            }
            let (_, python) = running_listeners(Path::new(""), &|_, _| None);
            if !python.is_empty() {
                let shown = python
                    .iter()
                    .map(|(pid, session)| format!("{session} (pid {pid})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                println!("{}", say!(bot, "Écoutes sync-telegram (Python) qui partagent ce dossier : {shown}", "sync-telegram (Python) listeners sharing this folder: {shown}"));
            }
            Ok(0)
        }
    }
}

fn group(bot: &Bot, command: GroupCommand) -> Result<i32> {
    match command {
        GroupCommand::Add { chat, session, member, title, force } => {
            let mut members = BTreeMap::new();
            for item in &member {
                let parsed = item
                    .split_once('=')
                    .and_then(|(uid, who)| Some((uid.trim().parse::<i64>().ok()?, who.trim())))
                    .filter(|(uid, who)| *uid > 0 && !who.is_empty());
                let Some((uid, who)) = parsed else {
                    bail!(say!(bot, "--member {item:?} : attendu ID=Nom, ID positif (par exemple 123456789=Alice)", "--member {item:?}: expected ID=Name, positive ID (for example 123456789=Alice)"));
                };
                members.insert(uid, who.to_string());
            }
            let data = bot.group_add(chat, &session, &members, title.as_deref(), force)?;
            let id = data.int("chat").unwrap_or(chat);
            let shown_members = data
                .object("members")
                .map(|m| {
                    m.iter()
                        .map(|(uid, who)| format!("{} ({uid})", who.as_str().unwrap_or("")))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| say!(bot, "aucun", "none"));
            let title = data.text("title").unwrap_or("");
            let bound = data.text("session").unwrap_or("");
            let moved = if id != chat {
                say!(bot, " (le groupe {chat} est devenu le supergroupe {id})", " (group {chat} became supergroup {id})")
            } else {
                String::new()
            };
            println!("{}", say!(bot, "Groupe {id} « {title} » → session {bound} ; membres : {shown_members}{moved}", "Group {id} \"{title}\" → session {bound}; members: {shown_members}{moved}"));
            warn_old_listeners(bot);
            Ok(0)
        }
        GroupCommand::Remove { chat, member } => {
            bot.group_remove(chat, member)?;
            match member {
                Some(member) => println!("{}", say!(bot, "Groupe {chat} : membre {member} retiré.", "Group {chat}: member {member} removed.")),
                None => println!("{}", say!(bot, "Groupe {chat} : oublié.", "Group {chat}: forgotten.")),
            }
            Ok(0)
        }
        GroupCommand::List => {
            let known = bot.groups();
            if known.is_empty() {
                println!("{}", say!(bot, "Aucun groupe enregistré.", "No registered group."));
            }
            for (chat, data) in &known {
                let members = data
                    .object("members")
                    .map(|m| {
                        m.iter()
                            .map(|(uid, who)| format!("{} ({uid})", who.as_str().unwrap_or("")))
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| say!(bot, "aucun", "none"));
                let title = data.text("title").unwrap_or("");
                let session = data.text("session").unwrap_or("");
                let mut topics: Vec<&str> = data
                    .object("topics")
                    .map(|topics| topics.values().filter_map(|name| name.as_str()).collect())
                    .unwrap_or_default();
                topics.sort_unstable();
                let topics = if topics.is_empty() {
                    String::new()
                } else {
                    let shown = topics.join(", ");
                    say!(bot, " ; sujets : {shown}", "; topics: {shown}")
                };
                println!("{}", say!(bot, "{chat}  « {title} » → {session}  membres : {members}{topics}", "{chat}  \"{title}\" → {session}  members: {members}{topics}"));
            }
            let unknown = bot.unknown_groups();
            if !unknown.is_empty() {
                let shown = unknown
                    .iter()
                    .map(|(chat, title)| format!("{chat} « {title} »"))
                    .collect::<Vec<_>>()
                    .join(", ");
                println!("{}", say!(bot, "Vus, non enregistrés : {shown}", "Seen, not registered: {shown}"));
            }
            Ok(0)
        }
    }
}

fn warn_old_listeners(bot: &Bot) {
    let old = bot.old_listeners();
    if old.is_empty() {
        return;
    }
    let shown = old
        .iter()
        .map(|(pid, session)| format!("{session} (pid {pid})"))
        .collect::<Vec<_>>()
        .join(", ");
    eprintln!("{}", say!(
        bot,
        "Attention : {shown} écoute(nt) encore avec l’ancien code. Les relancer (un message à chacune suffit) avant d’écrire dans le groupe.",
        "Warning: {shown} still listen(s) with old code. Restart them (one message to each is enough) before writing in the group."
    ));
}

fn sessions(bot: &Bot) {
    let known = bot.sessions();
    if known.is_empty() {
        println!("{}", say!(bot, "Aucune session.", "No session."));
    }
    let at = store::now();
    let mut all: Vec<_> = known.values().collect();
    all.sort_by(|a, b| b.float("last_listen").partial_cmp(&a.float("last_listen")).unwrap_or(std::cmp::Ordering::Equal));
    for data in all {
        let name = data.text("name").unwrap_or("");
        let state = if bot.listening(name) {
            say!(bot, "à l’écoute", "listening")
        } else if data.flag("stopped") {
            say!(bot, "arrêtée", "stopped")
        } else if data.float("last_listen") > 0.0 {
            let when = text::stamp(data.float("last_listen"), at);
            say!(bot, "dernière écoute {when}", "last listened {when}")
        } else {
            say!(bot, "jamais", "never")
        };
        let mut extra = Vec::new();
        let aliases: Vec<&str> = data.list("aliases").iter().filter_map(|a| a.as_str()).collect();
        if !aliases.is_empty() {
            extra.push(format!("alias {}", aliases.join(", ")));
        }
        if let Some(thread) = data.int("thread_id") {
            extra.push(say!(bot, "fil {thread}", "topic {thread}"));
        }
        if let Some((_, group)) = bot.group_of(name) {
            let title = group.text("title").unwrap_or("");
            extra.push(say!(bot, "groupe « {title} »", "group \"{title}\""));
        }
        let waiting = bot.waiting(name);
        if waiting > 0 {
            extra.push(say!(bot, "{waiting} en attente", "{waiting} waiting"));
        }
        let extra = if extra.is_empty() { String::new() } else { format!("  ({})", extra.join("; ")) };
        println!("{name:28} {state:28} {}{extra}", data.text("cwd").unwrap_or(""));
    }
}

fn read(bot: &Bot, name: Option<&str>, limit: usize) {
    let entries: Vec<_> = bot
        .store
        .entries()
        .into_iter()
        .filter(|e| name.is_none() || e.text("session") == name)
        .collect();
    let shown = &entries[entries.len().saturating_sub(limit)..];
    if shown.is_empty() {
        println!("{}", say!(bot, "Aucun échange.", "No exchange."));
    }
    for entry in shown {
        let from = entry.text("from").unwrap_or("");
        let session = entry.text("session").filter(|s| !s.is_empty());
        let mut who = match from {
            "bot" => "Bot".to_string(),
            "claude" => session.unwrap_or("Claude").to_string(),
            _ => bot.speaker(entry),
        };
        let mut target = match session {
            Some(session) if !matches!(from, "claude" | "bot") => format!(" → {session}"),
            _ => String::new(),
        };
        if from == "groupe" {
            who = format!("{who} [{}]", bot.place(entry));
            target = match session {
                Some(session) => format!(" → {session}"),
                None => {
                    let how = entry.text("how").unwrap_or("");
                    say!(bot, " (ignoré : {how})", " (ignored: {how})")
                }
            };
        } else if entry.int("chat_id").is_some_and(|c| c != 0) && matches!(from, "claude" | "bot") {
            target = format!(" → {}", bot.place(entry));
        }
        let when = text::day_and_time(entry.float("at"));
        let said = entry.text("text").unwrap_or("");
        println!("[{when}] {who}{target} : {said}");
    }
}
