use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SIGNING_IDENTITY: &str = "Developer ID Application";
/// Oldest macOS the app runs on (matches Info.plist LSMinimumSystemVersion).
/// swiftc and cmake otherwise default to the build machine's own version,
/// which shipped 5.0.7-5.2.0 requiring macOS 27.
const MACOS_DEPLOYMENT_TARGET: &str = "14.0";
/// Built for every Apple Silicon Mac, not tuned to the build machine: a
/// native M2 build uses i8mm instructions that crash on M1.
const WHISPER_BUILD_DIR: &str = "/tmp/whisper.cpp/build-portable";
const SPARKLE_VERSION: &str = "2.9.0";
const SPARKLE_RELEASE_URL: &str =
    "https://github.com/sparkle-project/Sparkle/releases/download/2.9.0/Sparkle-for-Swift-Package-Manager.zip";
const SPARKLE_KEY_ACCOUNT: &str = "CharlonTank-agents-sleep-preventer";
const LEGACY_SPARKLE_KEY_ACCOUNT: &str = "CharlonTank-claude-sleep-preventer";
const SPARKLE_APPCAST_ASSET_NAME: &str = "appcast.xml";
/// Release CI only: file holding the Sparkle private key (`generate_keys -x`),
/// used instead of the build Mac's keychain.
const SPARKLE_KEY_FILE_ENV: &str = "SPARKLE_KEY_FILE";
/// Release CI only: App Store Connect API key for notarytool, used instead of
/// the build Mac's "notary" keychain profile. All three or none.
const NOTARY_KEY_ENV: [&str; 3] = ["NOTARY_KEY_PATH", "NOTARY_KEY_ID", "NOTARY_ISSUER_ID"];
const GITHUB_REPO: &str = "CharlonTank/agents-sleep-preventer";
const OWNED_HOOK_MARKERS: [&str; 4] = [
    "AgentsSleepPreventer.app/Contents/MacOS/asp",
    "/usr/local/bin/asp",
    "/usr/local/bin/agents-sleep-preventer",
    "claude-sleep-preventer",
];

struct AppcastArtifacts {
    appcast_path: PathBuf,
    release_notes_path: PathBuf,
}

#[derive(Parser)]
#[command(name = "xtask")]
#[command(about = "Build tasks for Agent Session Pilot")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Build a Windows executable and a portable ZIP (no publication)
    BuildWindows {
        #[arg(long, default_value = "x86_64-pc-windows-msvc")]
        target: String,
    },
    /// Build a signed and notarized DMG
    BuildDmg {
        /// Skip notarization (for local testing)
        #[arg(long)]
        skip_notarize: bool,
    },
    /// Clean all ASP data from the system
    Clean {
        /// Keep Whisper model data (~500 MB)
        #[arg(long)]
        keep_model: bool,
    },
    /// Complete test: clean, build DMG, and open it
    #[command(name = "complete-test", alias = "test")]
    CompleteTest {
        /// Skip notarization (for faster testing)
        #[arg(long)]
        skip_notarize: bool,
        /// Keep Whisper model data (~500 MB)
        #[arg(long)]
        keep_model: bool,
    },
    /// Replace /Applications app with the latest build
    ReplaceApp {
        /// Open app after replacing
        #[arg(long)]
        open: bool,
    },
    /// Bump the version in Cargo.toml, Cargo.lock, Info.plist and README.md
    /// only (any OS): the first step of a release built by the Release workflow
    Bump {
        /// New version (e.g. 2.5.1)
        version: String,
    },
    /// Bump version and build/publish release artifacts
    Release {
        /// New version to release (e.g. 2.5.1)
        version: String,
        /// Skip notarization (for dry runs)
        #[arg(long)]
        skip_notarize: bool,
        /// Upload DMG to GitHub release
        #[arg(long)]
        upload: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    // Ensure we're in the right directory
    let project_root = project_root()?;
    std::env::set_current_dir(&project_root)?;
    // cargo, the cc crate and cmake all read it for every C/Rust object.
    std::env::set_var("MACOSX_DEPLOYMENT_TARGET", MACOS_DEPLOYMENT_TARGET);

    match cli.command {
        Commands::BuildWindows { target } => build_windows(&target),
        Commands::BuildDmg { skip_notarize } => build_dmg(skip_notarize),
        Commands::Clean { keep_model } => clean(keep_model),
        Commands::CompleteTest {
            skip_notarize,
            keep_model,
        } => complete_test(skip_notarize, keep_model),
        Commands::ReplaceApp { open } => replace_app(open),
        Commands::Bump { version } => bump_version(&version),
        Commands::Release {
            version,
            skip_notarize,
            upload,
        } => release(&version, skip_notarize, upload),
    }
}

fn build_windows(target: &str) -> Result<()> {
    if !matches!(target, "x86_64-pc-windows-msvc" | "aarch64-pc-windows-msvc") {
        bail!("Supported Windows targets: x86_64-pc-windows-msvc, aarch64-pc-windows-msvc");
    }
    if cfg!(windows) {
        run(
            "cargo",
            &[
                "build",
                "--release",
                "--locked",
                "--bin",
                "asp",
                "--target",
                target,
            ],
        )?;
    } else {
        // cargo-xwin obtains the Windows SDK and uses LLVM to link the .exe.
        // Install with: cargo install cargo-xwin --locked
        run(
            "cargo",
            &[
                "xwin",
                "build",
                "--release",
                "--locked",
                "--bin",
                "asp",
                "--target",
                target,
            ],
        )?;
    }
    let arch = target
        .split('-')
        .next()
        .context("Missing target architecture")?;
    let name = format!("AgentsSleepPreventer-{}-windows-{arch}", get_version()?);
    let dist = project_root()?.join("dist");
    let package = dist.join(&name);
    fs::create_dir_all(&package)?;
    fs::copy(
        format!("target/{target}/release/asp.exe"),
        package.join("asp.exe"),
    )?;
    let speech_dir = package.join("speech");
    if cfg!(windows) {
        run(
            "powershell.exe",
            &[
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                "windows/build-speech.ps1",
                "-OutputDirectory",
                speech_dir.to_str().context("Invalid speech directory")?,
            ],
        )?;
    } else {
        let source = std::env::var_os("ASP_WINDOWS_SPEECH_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                project_root()
                    .unwrap()
                    .join("target/windows-speech-runtime")
            });
        if !source.join("whisper-cli.exe").is_file() || !source.join("parakeet-cli.exe").is_file() {
            bail!("Build speech engines on Windows first, then set ASP_WINDOWS_SPEECH_DIR to the extracted speech folder (the Windows CI artifact includes it).");
        }
        fs::create_dir_all(&speech_dir)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                fs::copy(entry.path(), speech_dir.join(entry.file_name()))?;
            }
        }
    }
    fs::copy("windows/install.ps1", package.join("install.ps1"))?;
    fs::copy("windows/README.md", package.join("README.md"))?;
    fs::copy("LICENSE", package.join("LICENSE"))?;
    let archive = dist.join(format!("{name}.zip"));
    if cfg!(windows) {
        let status = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "$ErrorActionPreference = 'Stop'; Compress-Archive -Path (Join-Path $env:ASP_PACKAGE '*') -DestinationPath $env:ASP_ARCHIVE -Force"])
            .env("ASP_PACKAGE", &package).env("ASP_ARCHIVE", &archive).status()?;
        if !status.success() {
            bail!("Failed to package Windows ZIP");
        }
    } else {
        if archive.exists() {
            fs::remove_file(&archive)?;
        }
        run(
            "ditto",
            &[
                "-c",
                "-k",
                "--norsrc",
                package.to_str().context("Invalid package path")?,
                archive.to_str().context("Invalid archive path")?,
            ],
        )?;
    }
    println!("Windows package: {}", archive.display());
    Ok(())
}

fn complete_test(skip_notarize: bool, keep_model: bool) -> Result<()> {
    println!("=== Complete Test ===\n");

    // Step 1: Clean system before installing/testing
    println!(">>> Step 1: Cleaning system...\n");
    clean(keep_model)?;

    // Step 2: Build DMG
    println!("\n>>> Step 2: Building DMG...\n");
    build_dmg(skip_notarize)?;

    // Step 3: Open DMG
    println!("\n>>> Step 3: Opening DMG...");
    let version = get_version()?;
    let dmg_name = format!("AgentsSleepPreventer-{}.dmg", version);
    run("open", &[&dmg_name])?;

    println!("\n=== Test ready! ===");
    println!("DMG is open. Drag the app to Applications and launch it.");

    Ok(())
}

fn project_root() -> Result<PathBuf> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    for dir in manifest_dir.ancestors() {
        let cargo_toml_path = dir.join("Cargo.toml");
        let Ok(cargo_toml) = fs::read_to_string(&cargo_toml_path) else {
            continue;
        };
        if cargo_toml.contains("name = \"agents-sleep-preventer\"") {
            return Ok(dir.to_path_buf());
        }
    }

    bail!(
        "Could not locate agents-sleep-preventer Cargo.toml from {}",
        manifest_dir.display()
    )
}

fn get_version() -> Result<String> {
    let cargo_toml = fs::read_to_string("Cargo.toml")?;
    let parsed: toml::Value = cargo_toml.parse()?;
    let version = parsed["package"]["version"]
        .as_str()
        .context("Could not find version in Cargo.toml")?;
    Ok(version.to_string())
}

fn run(cmd: &str, args: &[&str]) -> Result<()> {
    println!("  Running: {} {}", cmd, args.join(" "));
    let status = Command::new(cmd).args(args).status()?;
    if !status.success() {
        bail!("Command failed: {} {:?}", cmd, args);
    }
    Ok(())
}

fn run_in_dir(cmd: &str, args: &[&str], dir: &Path) -> Result<()> {
    println!(
        "  Running: {} {} (cwd={})",
        cmd,
        args.join(" "),
        dir.display()
    );
    let status = Command::new(cmd).current_dir(dir).args(args).status()?;
    if !status.success() {
        bail!("Command failed: {} {:?} (cwd={})", cmd, args, dir.display());
    }
    Ok(())
}

fn run_output(cmd: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(cmd).args(args).output()?;
    if !output.status.success() {
        bail!(
            "Command failed: {} {:?}\n{}",
            cmd,
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn ensure_sparkle() -> Result<PathBuf> {
    let sparkle_root = Path::new("target").join("sparkle").join(SPARKLE_VERSION);
    let framework_dir = sparkle_root
        .join("Sparkle.xcframework")
        .join("macos-arm64_x86_64")
        .join("Sparkle.framework");
    let generate_appcast = sparkle_root.join("bin").join("generate_appcast");
    let generate_keys = sparkle_root.join("bin").join("generate_keys");

    if framework_dir.exists() && generate_appcast.exists() && generate_keys.exists() {
        return Ok(sparkle_root);
    }

    println!("  Downloading Sparkle {}...", SPARKLE_VERSION);
    fs::create_dir_all("target/sparkle")?;

    let archive_path = Path::new("target")
        .join("sparkle")
        .join(format!("Sparkle-{}.zip", SPARKLE_VERSION));
    if archive_path.exists() {
        fs::remove_file(&archive_path)?;
    }
    if sparkle_root.exists() {
        fs::remove_dir_all(&sparkle_root)?;
    }

    run(
        "curl",
        &[
            "-L",
            "-o",
            archive_path.to_str().unwrap(),
            SPARKLE_RELEASE_URL,
        ],
    )?;

    fs::create_dir_all(&sparkle_root)?;
    run(
        "ditto",
        &[
            "-x",
            "-k",
            archive_path.to_str().unwrap(),
            sparkle_root.to_str().unwrap(),
        ],
    )?;

    if !framework_dir.exists() {
        bail!(
            "Sparkle framework missing after extraction: {}",
            framework_dir.display()
        );
    }

    Ok(sparkle_root)
}

fn github_repo_url() -> String {
    format!("https://github.com/{}", GITHUB_REPO)
}

fn latest_appcast_url() -> String {
    format!(
        "{}/releases/latest/download/{}",
        github_repo_url(),
        SPARKLE_APPCAST_ASSET_NAME
    )
}

fn release_asset_base_url(version: &str) -> String {
    format!("{}/releases/download/v{}/", github_repo_url(), version)
}

fn release_tag_url(version: &str) -> String {
    format!("{}/releases/tag/v{}", github_repo_url(), version)
}

fn release_title(version: &str) -> String {
    format!("Agent Session Pilot {}", version)
}

fn copy_with_ditto(src: &Path, dst: &Path) -> Result<()> {
    if dst.exists() {
        if dst.is_dir() {
            fs::remove_dir_all(dst)?;
        } else {
            fs::remove_file(dst)?;
        }
    }

    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }

    run("ditto", &[src.to_str().unwrap(), dst.to_str().unwrap()])?;
    Ok(())
}

/// Dictation feedback cues played on hotkey press/release.
fn copy_dictation_sounds(resources_dir: &Path) -> Result<()> {
    for sound in ["dictation-start.wav", "dictation-stop.wav"] {
        let src = Path::new("sounds").join(sound);
        if src.exists() {
            fs::copy(&src, resources_dir.join(sound))
                .with_context(|| format!("Failed to copy {}", src.display()))?;
        }
    }
    Ok(())
}

fn codesign_runtime(path: &Path) -> Result<()> {
    run(
        "codesign",
        &[
            "--force",
            "--options",
            "runtime",
            "--sign",
            SIGNING_IDENTITY,
            path.to_str().unwrap(),
        ],
    )
}

fn codesign_runtime_with_entitlements(path: &Path, entitlements: &Path) -> Result<()> {
    run(
        "codesign",
        &[
            "--force",
            "--options",
            "runtime",
            "--entitlements",
            entitlements.to_str().unwrap(),
            "--sign",
            SIGNING_IDENTITY,
            path.to_str().unwrap(),
        ],
    )
}

fn codesign_dmg(path: &Path) -> Result<()> {
    run(
        "codesign",
        &[
            "--force",
            "--sign",
            SIGNING_IDENTITY,
            path.to_str().unwrap(),
        ],
    )?;
    run(
        "codesign",
        &["--verify", "--verbose=2", path.to_str().unwrap()],
    )
}

fn build_menubar(sparkle_framework_slice: &Path) -> Result<()> {
    let target = format!("arm64-apple-macos{MACOS_DEPLOYMENT_TARGET}");
    run(
        "swiftc",
        &[
            "swift/menubar.swift",
            "-target",
            &target,
            "-parse-as-library",
            "-O",
            "-F",
            sparkle_framework_slice.to_str().unwrap(),
            "-framework",
            "Sparkle",
            "-Xlinker",
            "-rpath",
            "-Xlinker",
            "@executable_path/../Frameworks",
            "-o",
            "target/release/AgentsSleepPreventer",
        ],
    )
}

/// Fails the build when any executable needs a newer macOS than
/// MACOS_DEPLOYMENT_TARGET: it would not even launch there.
fn verify_deployment_target(binaries: &[PathBuf]) -> Result<()> {
    let supported = parse_macos_version(MACOS_DEPLOYMENT_TARGET);
    for binary in binaries {
        let output = run_output("vtool", &["-show-build", binary.to_str().unwrap()])?;
        let minos = output
            .lines()
            .filter_map(|line| line.trim().strip_prefix("minos "))
            .map(|version| parse_macos_version(version.trim()))
            .max()
            .with_context(|| format!("No minos in {}", binary.display()))?;
        if minos > supported {
            bail!(
                "{} requires macOS {}.{}, above the supported {}",
                binary.display(),
                minos.0,
                minos.1,
                MACOS_DEPLOYMENT_TARGET
            );
        }
    }
    Ok(())
}

fn parse_macos_version(version: &str) -> (u32, u32) {
    let mut parts = version.split('.').map(|part| part.parse().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
}

/// Compiles the Icon Composer icon (AppIcon.icon) into the bundle: Assets.car,
/// whose shape macOS 26+ draws itself (a legacy icns there gets shrunk onto a
/// gray plate), and AppIcon.icns for older macOS. Info.plist names both
/// (CFBundleIconName / CFBundleIconFile).
fn compile_app_icon(resources_dir: &Path) -> Result<()> {
    let partial_plist = std::env::temp_dir().join("asp-app-icon-partial.plist");
    run(
        "xcrun",
        &[
            "actool",
            "AppIcon.icon",
            "--compile",
            resources_dir.to_str().unwrap(),
            "--platform",
            "macosx",
            "--minimum-deployment-target",
            MACOS_DEPLOYMENT_TARGET,
            "--app-icon",
            "AppIcon",
            "--output-partial-info-plist",
            partial_plist.to_str().unwrap(),
        ],
    )?;
    for compiled in ["Assets.car", "AppIcon.icns"] {
        if !resources_dir.join(compiled).exists() {
            bail!("actool did not produce {compiled}");
        }
    }
    Ok(())
}

fn whisper_cli_path() -> PathBuf {
    Path::new(WHISPER_BUILD_DIR).join("bin/whisper-cli")
}

fn ensure_whisper_cli() -> Result<()> {
    let whisper_cli_path = whisper_cli_path();
    if whisper_cli_path.exists() {
        return Ok(());
    }

    println!("  whisper-cli missing, building from source...");

    let repo_dir = Path::new("/tmp/whisper.cpp");
    if !repo_dir.exists() {
        run(
            "git",
            &[
                "clone",
                "https://github.com/ggerganov/whisper.cpp",
                "/tmp/whisper.cpp",
            ],
        )?;
    }

    let build_dir = Path::new(WHISPER_BUILD_DIR);
    fs::create_dir_all(build_dir)?;

    let cmake_args = [
        "..".to_string(),
        "-DBUILD_SHARED_LIBS=OFF".to_string(),
        "-DGGML_METAL=ON".to_string(),
        "-DCMAKE_BUILD_TYPE=Release".to_string(),
        "-DGGML_CCACHE=OFF".to_string(),
        "-DGGML_OPENMP=OFF".to_string(),
        "-DCMAKE_WARN_DEPRECATED=OFF".to_string(),
        format!("-DCMAKE_OSX_DEPLOYMENT_TARGET={MACOS_DEPLOYMENT_TARGET}"),
        // M1 baseline (Apple A14): no i8mm/bf16, which M2+ add.
        "-DGGML_NATIVE=OFF".to_string(),
        "-DGGML_CPU_ARM_ARCH=armv8.4-a+dotprod+fp16".to_string(),
    ];
    let cmake_args_ref: Vec<&str> = cmake_args.iter().map(String::as_str).collect();
    run_in_dir("cmake", &cmake_args_ref, build_dir)?;

    let jobs = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8);
    run_in_dir("make", &[&format!("-j{}", jobs), "whisper-cli"], build_dir)?;

    if !whisper_cli_path.exists() {
        bail!(
            "whisper-cli build failed (missing {})",
            whisper_cli_path.display()
        );
    }

    Ok(())
}

fn build_release_notes(version: &str, output_path: &Path) -> Result<()> {
    let overrides_path = Path::new("release-notes").join(format!("{}.md", version));
    if overrides_path.exists() {
        fs::copy(overrides_path, output_path)?;
        return Ok(());
    }

    let notes = format!(
        "# Agent Session Pilot {version}\n\nThis release includes improvements and fixes.\n\nSee the full release notes on GitHub:\n{release_url}\n",
        release_url = release_tag_url(version)
    );
    fs::write(output_path, notes)?;
    Ok(())
}

fn generate_appcast(version: &str) -> Result<AppcastArtifacts> {
    let sparkle_root = ensure_sparkle()?;
    let generate_appcast_bin = sparkle_root.join("bin").join("generate_appcast");
    let staging_dir = Path::new("target").join("release").join("sparkle-appcast");
    if staging_dir.exists() {
        fs::remove_dir_all(&staging_dir)?;
    }
    fs::create_dir_all(&staging_dir)?;

    let dmg_name = format!("AgentsSleepPreventer-{}.dmg", version);
    let dmg_source = Path::new(&dmg_name);
    let dmg_staging_path = staging_dir.join(&dmg_name);
    fs::copy(dmg_source, &dmg_staging_path)?;

    let release_notes_path = staging_dir.join(format!("AgentsSleepPreventer-{}.md", version));
    build_release_notes(version, &release_notes_path)?;

    let appcast_path = staging_dir.join(SPARKLE_APPCAST_ASSET_NAME);
    let download_prefix = release_asset_base_url(version);
    let release_url = release_tag_url(version);
    let repo_url = github_repo_url();
    let common_args = [
        "--download-url-prefix",
        download_prefix.as_str(),
        "--embed-release-notes",
        "--full-release-notes-url",
        release_url.as_str(),
        "--link",
        repo_url.as_str(),
        "--versions",
        version,
        "-o",
        appcast_path.to_str().unwrap(),
        staging_dir.to_str().unwrap(),
    ];

    // The release CI has no keychain: it hands the private key over as a file.
    let key_choices: Vec<(String, [OsString; 2])> = match std::env::var_os(SPARKLE_KEY_FILE_ENV) {
        Some(key_file) => vec![(
            format!("the key file in {SPARKLE_KEY_FILE_ENV}"),
            ["--ed-key-file".into(), key_file],
        )],
        None => [SPARKLE_KEY_ACCOUNT, LEGACY_SPARKLE_KEY_ACCOUNT]
            .into_iter()
            .map(|account| {
                (
                    format!("key account {account}"),
                    ["--account".into(), account.into()],
                )
            })
            .collect(),
    };
    let generated = key_choices.iter().any(|(label, key_args)| {
        println!("  Generating Sparkle appcast with {label}");
        Command::new(&generate_appcast_bin)
            .args(key_args)
            .args(common_args)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    });

    if !generated {
        let tried: Vec<&str> = key_choices
            .iter()
            .map(|(label, _)| label.as_str())
            .collect();
        bail!(
            "Failed to generate Sparkle appcast with {}",
            tried.join(" or ")
        );
    }

    if !appcast_path.exists() {
        bail!(
            "Failed to generate Sparkle appcast at {}",
            appcast_path.display()
        );
    }

    verify_appcast_file(version, &appcast_path)?;

    Ok(AppcastArtifacts {
        appcast_path,
        release_notes_path,
    })
}

/// notarytool arguments: the App Store Connect API key named by NOTARY_KEY_ENV
/// (release CI), else the build Mac's "notary" keychain profile.
fn notary_credentials() -> Result<Vec<String>> {
    let values: Vec<Option<String>> = NOTARY_KEY_ENV
        .iter()
        .map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .collect();
    match values.as_slice() {
        [Some(key_path), Some(key_id), Some(issuer_id)] => Ok(vec![
            "--key".to_string(),
            key_path.clone(),
            "--key-id".to_string(),
            key_id.clone(),
            "--issuer".to_string(),
            issuer_id.clone(),
        ]),
        [None, None, None] => Ok(vec!["--keychain-profile".to_string(), "notary".to_string()]),
        _ => bail!(
            "Set all of {} or none of them (then the \"notary\" keychain profile is used)",
            NOTARY_KEY_ENV.join(", ")
        ),
    }
}

fn build_dmg(skip_notarize: bool) -> Result<()> {
    let version = get_version()?;
    let dmg_name = format!("AgentsSleepPreventer-{}.dmg", version);
    let sparkle_root = ensure_sparkle()?;
    let sparkle_framework_slice = sparkle_root.join("Sparkle.xcframework/macos-arm64_x86_64");
    let sparkle_framework = sparkle_framework_slice.join("Sparkle.framework");
    // Checked before the long build so a half-set CI environment fails fast.
    let notary_credentials = notary_credentials()?;

    println!("=== Building Agent Session Pilot v{} DMG ===\n", version);

    // Step 1: Build release
    println!("[1/9] Building release...");
    run("cargo", &["build", "--release"])?;

    // Step 2: Build Swift menubar app
    println!("[2/9] Building menubar app (Swift)...");
    let menubar_src = Path::new("swift/menubar.swift");
    if !menubar_src.exists() {
        bail!("swift/menubar.swift not found");
    }
    fs::create_dir_all("target/release")?;
    build_menubar(&sparkle_framework_slice)?;

    // Step 3: Ensure whisper-cli
    println!("[3/9] Ensuring whisper-cli...");
    ensure_whisper_cli()?;

    // Step 4: Create app bundle
    println!("[4/9] Creating app bundle...");
    let bundle_dir = Path::new("target/release/bundle");
    let app_dir = bundle_dir.join("AgentsSleepPreventer.app");
    let contents_dir = app_dir.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    let frameworks_dir = contents_dir.join("Frameworks");
    let resources_dir = contents_dir.join("Resources");

    // Clean and recreate
    if bundle_dir.exists() {
        fs::remove_dir_all(bundle_dir)?;
    }
    fs::create_dir_all(&macos_dir)?;
    fs::create_dir_all(&frameworks_dir)?;
    fs::create_dir_all(&resources_dir)?;

    // Copy main app binary (Swift)
    fs::copy(
        "target/release/AgentsSleepPreventer",
        macos_dir.join("AgentsSleepPreventer"),
    )?;
    // Copy Rust CLI binary
    fs::copy("target/release/asp", macos_dir.join("asp"))?;
    fs::copy("Info.plist", contents_dir.join("Info.plist"))?;
    compile_app_icon(&resources_dir)?;
    copy_with_ditto(
        &sparkle_framework,
        &frameworks_dir.join("Sparkle.framework"),
    )?;

    // Copy bundled binaries to Resources
    fs::copy(whisper_cli_path(), resources_dir.join("whisper-cli"))?;
    copy_dictation_sounds(&resources_dir)?;
    verify_deployment_target(&[
        macos_dir.join("AgentsSleepPreventer"),
        macos_dir.join("asp"),
        resources_dir.join("whisper-cli"),
    ])?;

    // Step 5: Sign bundled binaries and Sparkle before the app bundle itself
    println!("[5/9] Signing bundled binaries...");
    codesign_runtime(&macos_dir.join("asp"))?;
    codesign_runtime(&resources_dir.join("whisper-cli"))?;
    let sparkle_bundle = frameworks_dir.join("Sparkle.framework");
    codesign_runtime(&sparkle_bundle.join("Versions/B/Autoupdate"))?;
    codesign_runtime(&sparkle_bundle.join("Versions/B/XPCServices/Downloader.xpc"))?;
    codesign_runtime(&sparkle_bundle.join("Versions/B/XPCServices/Installer.xpc"))?;
    codesign_runtime(&sparkle_bundle.join("Versions/B/Updater.app"))?;
    codesign_runtime(&sparkle_bundle)?;

    // Step 7: Sign the app with entitlements
    println!("[6/9] Signing app with entitlements...");
    codesign_runtime_with_entitlements(&app_dir, Path::new("Entitlements.plist"))?;

    // Step 8: Create DMG staging folder with Applications symlink
    println!("[7/9] Creating DMG staging folder...");
    let staging_dir = Path::new("target/release/dmg-staging");
    if staging_dir.exists() {
        fs::remove_dir_all(staging_dir)?;
    }
    fs::create_dir_all(staging_dir)?;

    // Copy app to staging preserving Sparkle framework symlinks and code signatures
    copy_with_ditto(&app_dir, &staging_dir.join("AgentsSleepPreventer.app"))?;

    // Create Applications symlink - THIS IS THE KEY PART
    #[cfg(unix)]
    std::os::unix::fs::symlink("/Applications", staging_dir.join("Applications"))?;

    // Step 9: Create DMG
    println!("[8/9] Creating DMG...");
    if Path::new(&dmg_name).exists() {
        fs::remove_file(&dmg_name)?;
    }
    run(
        "hdiutil",
        &[
            "create",
            "-volname",
            "Agent Session Pilot",
            "-srcfolder",
            staging_dir.to_str().unwrap(),
            "-ov",
            "-format",
            "UDZO",
            &dmg_name,
        ],
    )?;

    println!("  Signing DMG...");
    codesign_dmg(Path::new(&dmg_name))?;

    // Cleanup staging
    fs::remove_dir_all(staging_dir)?;

    if skip_notarize {
        println!("\n[SKIP] Skipping notarization (--skip-notarize flag set)");
    } else {
        // Step 10: Notarize & Staple
        println!("[10/10] Notarizing (this may take a few minutes)...");
        let mut notarize_args = vec![
            "notarytool".to_string(),
            "submit".to_string(),
            dmg_name.clone(),
        ];
        notarize_args.extend(notary_credentials);
        notarize_args.push("--wait".to_string());
        let notarize_args: Vec<&str> = notarize_args.iter().map(String::as_str).collect();
        run("xcrun", &notarize_args)?;

        println!("  Stapling...");
        run("xcrun", &["stapler", "staple", &dmg_name])?;
        run("stapler", &["validate", &dmg_name])?;
        run("spctl", &["-a", "-vv", "-t", "install", &dmg_name])?;
    }

    println!("\n=== Done! ===");
    println!("DMG created: {}", dmg_name);
    println!("\nTo install: open {}", dmg_name);

    Ok(())
}

fn hook_value_contains_owned_command(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(text) => OWNED_HOOK_MARKERS
            .iter()
            .any(|marker| text.contains(marker)),
        serde_json::Value::Array(values) => values.iter().any(hook_value_contains_owned_command),
        serde_json::Value::Object(map) => map.values().any(hook_value_contains_owned_command),
        _ => false,
    }
}

fn remove_owned_hooks_from_group(group: &mut serde_json::Value) -> bool {
    let Some(hooks) = group
        .get_mut("hooks")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return false;
    };

    let before = hooks.len();
    hooks.retain(|hook| !hook_value_contains_owned_command(hook));
    before != hooks.len()
}

fn remove_owned_hook_groups(hooks: &mut serde_json::Value) -> bool {
    let Some(events) = hooks.as_object_mut() else {
        return false;
    };

    let mut changed = false;
    for groups in events.values_mut() {
        let Some(groups) = groups.as_array_mut() else {
            continue;
        };

        for group in groups.iter_mut() {
            if remove_owned_hooks_from_group(group) {
                changed = true;
            }
        }

        let before = groups.len();
        groups.retain(|group| {
            group
                .get("hooks")
                .and_then(serde_json::Value::as_array)
                .map(|hooks| !hooks.is_empty())
                .unwrap_or(true)
        });
        changed |= before != groups.len();
    }

    changed
}

fn prune_empty_hook_events(hooks: &mut serde_json::Value) {
    if let Some(events) = hooks.as_object_mut() {
        events.retain(|_, groups| {
            groups
                .as_array()
                .map(|groups| !groups.is_empty())
                .unwrap_or(true)
        });
    }
}

/// Substrings identifying ASP-owned hook entries in ~/.claude/settings.json.
const CLAUDE_HOOK_MARKERS: [&str; 5] = [
    ".claude/hooks/prevent-sleep.sh",
    ".claude/hooks/refresh-sleep.sh",
    ".claude/hooks/allow-sleep.sh",
    ".claude/hooks/agent-attention.sh",
    ".claude/hooks/agent-interrupted.sh",
];

fn hook_value_contains_asp_command(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(text) => OWNED_HOOK_MARKERS
            .iter()
            .chain(CLAUDE_HOOK_MARKERS.iter())
            .any(|marker| text.contains(marker)),
        serde_json::Value::Array(values) => values.iter().any(hook_value_contains_asp_command),
        serde_json::Value::Object(map) => map.values().any(hook_value_contains_asp_command),
        _ => false,
    }
}

/// Remove ASP-owned hook groups from a Claude settings.json "hooks" object,
/// dropping events left empty. User hooks are preserved. Returns true when
/// something was removed.
fn remove_asp_hook_groups(hooks: &mut serde_json::Value) -> bool {
    let Some(events) = hooks.as_object_mut() else {
        return false;
    };

    let mut changed = false;
    for groups in events.values_mut() {
        let Some(groups) = groups.as_array_mut() else {
            continue;
        };

        for group in groups.iter_mut() {
            if let Some(group_hooks) = group
                .get_mut("hooks")
                .and_then(serde_json::Value::as_array_mut)
            {
                let before = group_hooks.len();
                group_hooks.retain(|hook| !hook_value_contains_asp_command(hook));
                changed |= before != group_hooks.len();
            }
        }

        let before = groups.len();
        groups.retain(|group| {
            group
                .get("hooks")
                .and_then(serde_json::Value::as_array)
                .map(|hooks| !hooks.is_empty())
                .unwrap_or(true)
        });
        changed |= before != groups.len();
    }

    prune_empty_hook_events(hooks);
    changed
}

fn clean_codex_hooks(home: &Path) -> Result<()> {
    let hooks_file = home.join(".codex/hooks.json");
    if !hooks_file.exists() {
        return Ok(());
    }

    let content = fs::read_to_string(&hooks_file)
        .with_context(|| format!("Failed to read {}", hooks_file.display()))?;
    let Ok(mut hooks_json) = serde_json::from_str::<serde_json::Value>(&content) else {
        println!(
            "  Could not parse {}, leaving it unchanged",
            hooks_file.display()
        );
        return Ok(());
    };

    let changed = hooks_json
        .get_mut("hooks")
        .map(remove_owned_hook_groups)
        .unwrap_or(false);
    if !changed {
        return Ok(());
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
            println!("  Removed {}", hooks_file.display());
            return Ok(());
        }
    }

    fs::write(&hooks_file, serde_json::to_string_pretty(&hooks_json)?)
        .with_context(|| format!("Failed to write {}", hooks_file.display()))?;
    println!("  Removed ASP Codex hooks from {}", hooks_file.display());

    Ok(())
}

fn clean(keep_model: bool) -> Result<()> {
    println!("=== Agent Session Pilot Cleanup ===\n");
    if keep_model {
        println!("(Keeping Whisper models)\n");
    }

    // Kill running processes
    println!("Killing running processes...");
    let _ = Command::new("pkill")
        .args(["-f", "/AgentsSleepPreventer.app/Contents/MacOS/asp"])
        .status();
    let _ = Command::new("pkill").args(["-x", "asp"]).status();
    let _ = Command::new("pkill")
        .args(["-f", "claude-sleep-preventer"])
        .status();
    let _ = Command::new("pkill")
        .args(["-f", "AgentsSleepPreventer"])
        .status();
    let _ = Command::new("pkill")
        .args(["-f", "ClaudeSleepPreventer"])
        .status();

    // Remove app from Applications
    println!("Removing app...");
    let _ = fs::remove_dir_all("/Applications/AgentsSleepPreventer.app");
    let _ = fs::remove_dir_all("/Applications/ClaudeSleepPreventer.app");

    // Remove app data
    println!("Removing app data...");
    if let Some(home) = dirs::home_dir() {
        clean_app_support_dir(
            &home.join("Library/Application Support/AgentsSleepPreventer"),
            keep_model,
        )?;
        clean_app_support_dir(
            &home.join("Library/Application Support/ClaudeSleepPreventer"),
            keep_model,
        )?;
        clean_app_support_dir(&home.join(".local/share/AgentsSleepPreventer"), keep_model)?;
        clean_app_support_dir(&home.join(".local/share/ClaudeSleepPreventer"), keep_model)?;

        let _ = fs::remove_dir_all(home.join("Library/Logs/AgentsSleepPreventer"));
        let _ = fs::remove_dir_all(home.join("Library/Logs/ClaudeSleepPreventer"));
        let _ = fs::remove_dir_all(home.join("Library/Caches/AgentsSleepPreventer"));
        let _ = fs::remove_dir_all(home.join("Library/Caches/ClaudeSleepPreventer"));
        let _ = fs::remove_file(
            home.join("Library/Preferences/com.charlontank.agents-sleep-preventer.plist"),
        );
        let _ = fs::remove_file(
            home.join("Library/Preferences/com.charlontank.claude-sleep-preventer.plist"),
        );

        // Remove LaunchAgents
        println!("Removing LaunchAgents...");
        let uid = run_output("id", &["-u"])?;
        for label in [
            "com.charlontank.agents-sleep-preventer.plist",
            "com.charlontank.claude-sleep-preventer.plist",
        ] {
            let launch_agent = home.join("Library/LaunchAgents").join(label);
            if launch_agent.exists() {
                let _ = Command::new("launchctl")
                    .args([
                        "bootout",
                        &format!("gui/{}", uid.trim()),
                        launch_agent.to_str().unwrap(),
                    ])
                    .status();
                let _ = fs::remove_file(&launch_agent);
            }
        }

        // Remove ASP's Claude Code hook scripts only — the hooks dir may hold
        // user scripts (may be owned by root from old installations)
        println!("Removing Claude Code hooks...");
        let hooks_dir = home.join(".claude/hooks");
        let asp_scripts = [
            "prevent-sleep.sh",
            "refresh-sleep.sh",
            "allow-sleep.sh",
            "agent-attention.sh",
            "agent-interrupted.sh",
        ];
        let mut needs_sudo = false;
        for script in asp_scripts {
            let path = hooks_dir.join(script);
            if path.exists() && fs::remove_file(&path).is_err() {
                needs_sudo = true;
            }
        }
        if needs_sudo {
            // Owned by root: remove with admin privileges
            let cmd = asp_scripts
                .iter()
                .map(|script| format!("rm -f '{}'", hooks_dir.join(script).display()))
                .collect::<Vec<_>>()
                .join(" && ");
            let applescript = format!(
                "do shell script \"{}\" with administrator privileges",
                cmd.replace("\"", "\\\"")
            );
            let _ = Command::new("osascript")
                .args(["-e", &applescript])
                .status();
        }

        // Strip ASP-owned hook entries from settings.json, preserving user hooks
        let settings_path = home.join(".claude/settings.json");
        if settings_path.exists() {
            println!("Cleaning settings.json...");
            if let Ok(content) = fs::read_to_string(&settings_path) {
                if let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&content) {
                    if let Some(hooks) = json.get_mut("hooks") {
                        if remove_asp_hook_groups(hooks) {
                            let hooks_empty = hooks
                                .as_object()
                                .map(|events| events.is_empty())
                                .unwrap_or(false);
                            if hooks_empty {
                                json.as_object_mut().unwrap().remove("hooks");
                            }
                            let _ = fs::write(&settings_path, serde_json::to_string_pretty(&json)?);
                            println!("  Removed ASP hooks from settings.json");
                        }
                    }
                }
            }
        }

        println!("Removing Codex hooks...");
        clean_codex_hooks(&home)?;
    }

    // Hook state lives in the per-user temp dir since 5.0.4, in /tmp before.
    if let Ok(user_temp) = run_output("getconf", &["DARWIN_USER_TEMP_DIR"]) {
        let _ = fs::remove_dir_all(Path::new(user_temp.trim()).join("AgentsSleepPreventer"));
    }
    for dir in [
        "/tmp/agents_working_pids",
        "/tmp/claude_working_pids",
        "/tmp/asp_attention",
        "/tmp/asp_notifications",
    ] {
        let _ = fs::remove_dir_all(dir);
    }

    // Remove sudoers config
    println!("Removing sudoers config...");
    for sudoers_path in ["/etc/sudoers.d/agents-pmset", "/etc/sudoers.d/claude-pmset"] {
        let _ = Command::new("sudo")
            .args(["rm", "-f", sudoers_path])
            .status();
    }
    let _ = fs::remove_file("/usr/local/bin/asp");
    let _ = fs::remove_file("/usr/local/bin/agents-sleep-preventer");
    let _ = fs::remove_file("/usr/local/bin/claude-sleep-preventer");

    // Remove whisper-cli and models (Homebrew + local build)
    if keep_model {
        println!("Keeping whisper-cli and models...");
    } else {
        println!("Removing whisper-cli and models...");
        let _ = fs::remove_dir_all("/tmp/whisper.cpp");
        let _ = fs::remove_file("/opt/homebrew/bin/whisper-cli");
        let _ = fs::remove_file("/usr/local/bin/whisper-cli");
        let _ = fs::remove_dir_all("/opt/homebrew/share/whisper-cpp/models");
        let _ = fs::remove_dir_all("/usr/local/share/whisper-cpp/models");
    }

    // Reset TCC permissions
    println!("Resetting TCC permissions...");
    for permission in ["Microphone", "Accessibility", "ListenEvent"] {
        for bundle_id in [
            "com.charlontank.agents-sleep-preventer",
            "com.charlontank.claude-sleep-preventer",
        ] {
            let _ = Command::new("tccutil")
                .args(["reset", permission, bundle_id])
                .status();
        }
    }

    // Re-enable sleep
    println!("Re-enabling sleep...");
    let _ = Command::new("sudo")
        .args(["pmset", "-a", "disablesleep", "0"])
        .status();

    // Unmount any DMG
    println!("Unmounting DMG...");
    if Path::new("/Volumes/Agent Session Pilot").exists() {
        let _ = Command::new("hdiutil")
            .args(["detach", "/Volumes/Agent Session Pilot"])
            .status();
    }
    if Path::new("/Volumes/Claude Sleep Preventer").exists() {
        let _ = Command::new("hdiutil")
            .args(["detach", "/Volumes/Claude Sleep Preventer"])
            .status();
    }

    println!("\n=== Cleanup complete! ===");
    println!("You can now install a fresh version.");

    Ok(())
}

fn clean_app_support_dir(dir: &Path, keep_model: bool) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }

    if !keep_model {
        let _ = fs::remove_dir_all(dir);
        return Ok(());
    }

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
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

    Ok(())
}

fn replace_app(open_app: bool) -> Result<()> {
    let app_dir = Path::new("/Applications/AgentsSleepPreventer.app");
    if !app_dir.exists() {
        bail!("Missing /Applications/AgentsSleepPreventer.app");
    }
    let sparkle_root = ensure_sparkle()?;
    let sparkle_framework_slice = sparkle_root.join("Sparkle.xcframework/macos-arm64_x86_64");
    let sparkle_framework = sparkle_framework_slice.join("Sparkle.framework");

    println!("=== Replace App ===\n");
    println!("Building release...");
    run("cargo", &["build", "--release"])?;
    build_menubar(&sparkle_framework_slice)?;
    let bin_path = app_dir.join("Contents/MacOS/asp");
    let menubar_path = app_dir.join("Contents/MacOS/AgentsSleepPreventer");
    let plist_path = app_dir.join("Contents/Info.plist");
    let resources_dir = app_dir.join("Contents/Resources");
    let frameworks_dir = app_dir.join("Contents/Frameworks");
    fs::copy("target/release/asp", &bin_path)?;
    fs::copy("target/release/AgentsSleepPreventer", &menubar_path)?;
    verify_deployment_target(&[bin_path.clone(), menubar_path.clone()])?;
    fs::create_dir_all(&resources_dir)?;
    fs::create_dir_all(&frameworks_dir)?;
    copy_with_ditto(
        &sparkle_framework,
        &frameworks_dir.join("Sparkle.framework"),
    )?;
    fs::copy("Info.plist", &plist_path)?;
    copy_dictation_sounds(&resources_dir)?;
    compile_app_icon(&resources_dir)?;

    // Sign with the stable Developer ID (not ad hoc): TCC grants
    // (Accessibility/Microphone) are tied to the signing identity, and an
    // ad hoc signature changes every build, silently killing dictation.
    println!("Signing app...");
    run(
        "codesign",
        &[
            "--force",
            "--deep",
            "--sign",
            SIGNING_IDENTITY,
            app_dir.to_str().unwrap(),
        ],
    )?;

    if open_app {
        run("open", &[app_dir.to_str().unwrap()])?;
    }

    println!("App replaced: {}", app_dir.display());
    Ok(())
}

fn verify_appcast_file(version: &str, appcast_path: &Path) -> Result<()> {
    let content = fs::read_to_string(appcast_path)
        .with_context(|| format!("Failed to read {}", appcast_path.display()))?;
    let dmg_name = format!("AgentsSleepPreventer-{}.dmg", version);
    let required = [
        version.to_string(),
        dmg_name,
        release_asset_base_url(version),
        github_repo_url(),
        "sparkle:edSignature".to_string(),
    ];

    for needle in required {
        if !content.contains(&needle) {
            bail!(
                "Generated appcast {} does not contain required value: {}",
                appcast_path.display(),
                needle
            );
        }
    }

    Ok(())
}

fn release_exists(tag: &str) -> Result<bool> {
    let status = Command::new("gh")
        .args(["release", "view", tag, "--repo", GITHUB_REPO])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    Ok(status.success())
}

fn ensure_release_upload_ready(version: &str) -> Result<String> {
    let current = get_version()?;
    if current != version {
        bail!(
            "Version is still {}. Run `cargo xtask release {}` first, commit and push the version bump, then rerun `cargo xtask release {} --upload`.",
            current,
            version,
            version
        );
    }

    let tracked_status = run_output("git", &["status", "--porcelain", "--untracked-files=no"])?;
    if !tracked_status.trim().is_empty() {
        bail!(
            "Tracked files have uncommitted changes. Commit and push the release state before using --upload."
        );
    }

    let branch = run_output("git", &["branch", "--show-current"])?;
    let branch = branch.trim();
    if branch.is_empty() {
        bail!("Could not determine current git branch for release upload");
    }

    run("git", &["fetch", "origin", branch])?;

    let head = run_output("git", &["rev-parse", "HEAD"])?;
    let remote_ref = format!("origin/{}", branch);
    let remote_head = run_output("git", &["rev-parse", &remote_ref])?;
    let head = head.trim().to_string();
    if head != remote_head.trim() {
        bail!(
            "Current HEAD is not pushed to origin/{}. Push the release commit before using --upload.",
            branch
        );
    }

    Ok(head)
}

fn ensure_github_release(version: &str, release_notes_path: &Path, target: &str) -> Result<()> {
    let tag = format!("v{}", version);
    let title = release_title(version);
    let notes = release_notes_path
        .to_str()
        .context("Invalid release notes path")?;

    if release_exists(&tag)? {
        run(
            "gh",
            &[
                "release",
                "edit",
                &tag,
                "--repo",
                GITHUB_REPO,
                "--title",
                &title,
                "--notes-file",
                notes,
                "--target",
                target,
                "--latest",
            ],
        )?;
    } else {
        run(
            "gh",
            &[
                "release",
                "create",
                &tag,
                "--repo",
                GITHUB_REPO,
                "--title",
                &title,
                "--notes-file",
                notes,
                "--target",
                target,
                "--latest",
            ],
        )?;
    }

    Ok(())
}

fn upload_release_assets(version: &str, appcast_path: &Path) -> Result<()> {
    let windows_zip = format!("dist/AgentsSleepPreventer-{version}-windows-x86_64.zip");
    let linux_tar = format!("dist/AgentsSleepPreventer-{version}-linux-x86_64.tar.gz");
    let tag = format!("v{}", version);
    let dmg_name = format!("AgentsSleepPreventer-{}.dmg", version);
    run(
        "gh",
        &[
            "release",
            "upload",
            &tag,
            "--repo",
            GITHUB_REPO,
            &dmg_name,
            appcast_path.to_str().context("Invalid appcast path")?,
            &windows_zip,
            &linux_tar,
            "--clobber",
        ],
    )
}

fn verify_uploaded_release(version: &str) -> Result<()> {
    let tag = format!("v{}", version);
    let dmg_name = format!("AgentsSleepPreventer-{}.dmg", version);
    let release_json = run_output(
        "gh",
        &[
            "release",
            "view",
            &tag,
            "--repo",
            GITHUB_REPO,
            "--json",
            "assets,url",
        ],
    )?;
    let release: serde_json::Value = serde_json::from_str(&release_json)?;
    let assets = release
        .get("assets")
        .and_then(serde_json::Value::as_array)
        .context("GitHub release response did not include assets")?;

    let windows_name = format!("AgentsSleepPreventer-{version}-windows-x86_64.zip");
    let linux_name = format!("AgentsSleepPreventer-{version}-linux-x86_64.tar.gz");
    for required_asset in [
        &dmg_name,
        SPARKLE_APPCAST_ASSET_NAME,
        &windows_name,
        &linux_name,
    ] {
        let found = assets.iter().any(|asset| {
            asset
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(|name| name == required_asset)
                .unwrap_or(false)
        });
        if !found {
            bail!(
                "GitHub release {} is missing required asset {}",
                tag,
                required_asset
            );
        }
    }

    let latest_tag = run_output(
        "gh",
        &[
            "release",
            "view",
            "--repo",
            GITHUB_REPO,
            "--json",
            "tagName",
            "--jq",
            ".tagName",
        ],
    )?;
    if latest_tag.trim() != tag {
        bail!(
            "GitHub latest release is {}, expected {}",
            latest_tag.trim(),
            tag
        );
    }

    verify_latest_appcast(version)
}

fn verify_latest_appcast(version: &str) -> Result<()> {
    let dmg_name = format!("AgentsSleepPreventer-{}.dmg", version);
    let url = latest_appcast_url();

    for attempt in 1..=5 {
        let output = Command::new("curl").args(["-fsSL", &url]).output()?;
        if output.status.success() {
            let content = String::from_utf8_lossy(&output.stdout);
            if content.contains(version)
                && content.contains(&dmg_name)
                && content.contains("sparkle:edSignature")
            {
                return Ok(());
            }
        }

        if attempt < 5 {
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    }

    bail!(
        "Latest Sparkle appcast at {} did not expose version {} with {}",
        url,
        version,
        dmg_name
    )
}

fn publish_release(version: &str, artifacts: &AppcastArtifacts, target: &str) -> Result<()> {
    let windows_zip = format!("dist/AgentsSleepPreventer-{version}-windows-x86_64.zip");
    if !Path::new(&windows_zip).is_file() {
        bail!("Missing tested Windows package: {windows_zip}");
    }
    let linux_tar = format!("dist/AgentsSleepPreventer-{version}-linux-x86_64.tar.gz");
    if !Path::new(&linux_tar).is_file() {
        bail!("Missing tested Linux package (Linux CI artifact): {linux_tar}");
    }
    ensure_github_release(version, &artifacts.release_notes_path, target)?;
    upload_release_assets(version, &artifacts.appcast_path)?;
    verify_uploaded_release(version)?;
    Ok(())
}

fn release(version: &str, skip_notarize: bool, upload: bool) -> Result<()> {
    println!("=== Release {} ===\n", version);

    let upload_target = if upload {
        Some(ensure_release_upload_ready(version)?)
    } else {
        None
    };

    bump_version(version)?;
    ensure_whisper_cli()?;
    build_dmg(skip_notarize)?;
    let appcast_artifacts = generate_appcast(version)?;

    if let Some(target) = upload_target {
        publish_release(version, &appcast_artifacts, &target)?;
    }

    println!("Release artifacts ready for {}", version);
    Ok(())
}

fn bump_version(version: &str) -> Result<()> {
    let current = get_version()?;

    if current == version {
        return Ok(());
    }

    replace_version_in_file("Cargo.toml", &current, version)?;
    // Only the app's own entry: dependencies can share the version number
    // (dirs 5.0.1 did), and a blind replace corrupts the lockfile.
    let package_entry = |v: &str| format!("name = \"agents-sleep-preventer\"\nversion = \"{}\"", v);
    replace_version_in_file(
        "Cargo.lock",
        &package_entry(&current),
        &package_entry(version),
    )?;
    replace_version_in_file("Info.plist", &current, version)?;
    replace_version_in_file("README.md", &current, version)?;

    Ok(())
}

fn replace_version_in_file(path: &str, from: &str, to: &str) -> Result<()> {
    let content = fs::read_to_string(path)?;
    let updated = content.replace(from, to);
    if updated == content {
        bail!("No version string '{}' found in {}", from, path);
    }
    fs::write(path, updated)?;
    Ok(())
}
