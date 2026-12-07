//! The iOS runner.
//!
//! It builds the harness's Rust library for the destination, builds the app
//! and its hosted `XCTest` bundle around it with `xcodebuild`, and runs the
//! suite through `xcodebuild test`. Running through testmanagerd is what
//! installs the app for development — `SKTestSession` rejects any install
//! that is not one, so a `simctl` or `devicectl` app launch could never run
//! the `store` cases.
//!
//! The report travels as a file, not over the console. The test writes it
//! atomically to `Documents/waterkit-test-reports/waterkit-test-report.json`
//! inside the app's data container — a fixed path, safe because the runner
//! reads the report only after the test has finished, and a finished test
//! has always just written it. Build and test output still reach the
//! terminal, so a run can be followed live.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use cargo_metadata::{Message, TargetKind};
use eyre::{Context, Result};
use owo_colors::OwoColorize;
use tracing::{info, warn};
use waterkit_test_report::from_json;

use crate::{ensure_report_success, harness_feature, run_with_timeout, workspace_root};

/// Bundle identifier of the harness app, as `Info.plist` and the Xcode project
/// declare it.
const BUNDLE_ID: &str = "com.waterkit.test";

/// The Xcode project that builds the harness app, relative to the workspace
/// root.
const PROJECT: &str = "tests/ios/app/WaterKitTest.xcodeproj";

/// The shared scheme that builds the app and runs its hosted test bundle.
const SCHEME: &str = "WaterKitTest";

/// Manifest of the Rust library the app links, relative to the workspace root.
const HARNESS_MANIFEST: &str = "tests/ios/rust/Cargo.toml";

/// Where the test writes the report, inside the app's data container.
const REPORT_PATH: &str = "Documents/waterkit-test-reports/waterkit-test-report.json";

/// How long one `xcodebuild test` run may take: it installs the app, launches
/// it under testmanagerd with the test bundle injected, and runs every case.
///
/// The camera case dominates a device run: it may wait up to a minute for
/// someone to answer the camera access prompt, then streams from every camera
/// in turn with 15 s for each (an iPhone 16 Pro has four).
const RUN_TIMEOUT: Duration = Duration::from_secs(600);

/// Environment variable pinning the simulator UDID the harness targets.
///
/// When set, the harness binds to that exact simulator instead of discovering
/// a single booted device and re-boots it (after printing diagnostics) if
/// `CoreSimulator` shut it down while Cargo or Xcode was building.
const SIMULATOR_UDID_ENV: &str = "WATERKIT_SIMULATOR_UDID";

/// How long booting a simulator and waiting on `simctl bootstatus -b` may
/// take.
const SIMULATOR_BOOT_TIMEOUT: Duration = Duration::from_secs(180);

/// Arguments of `waterkit-test ios`.
#[derive(clap::Args)]
pub struct IosArgs {
    /// Path to the crate to run
    crate_path: PathBuf,

    /// Enable cases that need someone to act on the device during the run,
    /// such as switching its network
    #[arg(long)]
    interactive: bool,

    #[command(flatten)]
    device: Option<DeviceArgs>,
}

/// Selects a physical device instead of the booted simulator.
#[derive(clap::Args)]
struct DeviceArgs {
    /// Run on this paired physical device instead of the booted simulator: its
    /// UDID or name, as `xcrun devicectl list devices` shows it
    #[arg(long = "device", required = false)]
    device: String,

    /// Development team ID that signs the app. `xcodebuild` provisions the app
    /// automatically for this team, so Xcode must be signed in to an account
    /// that belongs to it
    #[arg(long, required = false)]
    team: String,

    /// SSH destination of the Mac the device is attached to, when that is not
    /// this Mac. The app is built and signed here; `xcodebuild
    /// test-without-building` runs it on that Mac
    #[arg(long)]
    ssh: Option<String>,
}

/// Runs the harness for one crate on the booted simulator or on a device.
pub fn run(args: IosArgs) -> Result<()> {
    info!("{}", "Preparing iOS test environment...".green().bold());

    let root = workspace_root();
    let feature = harness_feature(&args.crate_path)?;

    match args.device {
        None => run_on(&root, feature, args.interactive, &Simulator::select()?),
        Some(DeviceArgs {
            device,
            team,
            ssh: None,
        }) => {
            let work_dir = root.join("target/waterkit-test-ios/device");
            std::fs::create_dir_all(&work_dir)
                .with_context(|| format!("Failed to create {}", work_dir.display()))?;
            run_on(
                &root,
                feature,
                args.interactive,
                &Device {
                    id: device,
                    team,
                    host: LocalHost { work_dir },
                },
            )
        }
        Some(DeviceArgs {
            device,
            team,
            ssh: Some(destination),
        }) => run_on(
            &root,
            feature,
            args.interactive,
            &Device {
                id: device,
                team,
                host: SshHost::connect(destination)?,
            },
        ),
    }
}

fn run_on(
    root: &Path,
    feature: &str,
    interactive: bool,
    destination: &impl Destination,
) -> Result<()> {
    let library = build_library(root, destination.rust_target(), feature)?;
    let products = build_for_testing(root, destination, &library)?;

    destination.prepare(feature, &products)?;

    info!("{}", "Running the harness suite...".green().bold());
    destination.run_tests(feature, interactive, &products)?;

    let report_json = destination.report()?;
    let report = from_json(&report_json).context("Failed to parse the iOS test report")?;
    ensure_report_success(&report)
}

/// The harness's static library and the native link flags rustc reports for
/// it.
struct RustLibrary {
    /// The archive cargo built.
    archive: PathBuf,
    /// rustc's `native-static-libs` flags: every system library and framework
    /// the archive's crates declare with `#[link]`, which a static archive
    /// cannot carry to its consumer's link.
    link_flags: String,
}

/// Builds the harness's static library for `rust_target` and returns it with
/// the native link flags rustc reports for it.
fn build_library(root: &Path, rust_target: &str, feature: &str) -> Result<RustLibrary> {
    info!(
        "{}",
        format!("Building iOS test library for {rust_target}...")
            .yellow()
            .bold()
    );
    let manifest = root.join(HARNESS_MANIFEST);
    // `cargo rustc` passes `--print=native-static-libs` to the harness crate
    // alone, and Cargo replays the resulting note on a fresh unit as well as
    // on a rebuilt one. Diagnostics stay JSON on stdout, where the note can be
    // read; every other diagnostic is logged as rustc rendered it.
    let mut child = Command::new("cargo")
        .current_dir(root)
        .args([
            "rustc",
            "--lib",
            "--message-format=json-diagnostic-rendered-ansi",
        ])
        .arg("--manifest-path")
        .arg(&manifest)
        .args(["--target", rust_target, "--features", feature])
        .args(["--", "--print=native-static-libs"])
        .stdout(Stdio::piped())
        .spawn()
        .context("Failed to run cargo rustc")?;

    let stdout = child
        .stdout
        .take()
        .expect("cargo's stdout was requested as a pipe");
    let mut archive = None;
    let mut link_flags = None;
    for message in Message::parse_stream(BufReader::new(stdout)) {
        match message.context("Failed to read cargo's build messages")? {
            Message::CompilerArtifact(artifact)
                if artifact.manifest_path.as_std_path() == manifest
                    && artifact.target.is_kind(TargetKind::StaticLib) =>
            {
                archive = artifact
                    .filenames
                    .into_iter()
                    .find(|file| file.extension() == Some("a"));
            }
            Message::CompilerMessage(message) => {
                if let Some(flags) = message.message.message.strip_prefix("native-static-libs: ") {
                    link_flags = Some(app_link_flags(flags));
                } else if let Some(rendered) = message.message.rendered {
                    warn!("{}", rendered.trim_end());
                }
            }
            _ => {}
        }
    }

    let status = child.wait().context("Failed to wait for cargo rustc")?;
    if !status.success() {
        eyre::bail!("iOS test library build failed for {rust_target}");
    }
    let archive = archive
        .map(Into::into)
        .ok_or_else(|| eyre::eyre!("cargo built no static library from {}", manifest.display()))?;
    let link_flags = link_flags.ok_or_else(|| {
        eyre::eyre!(
            "rustc reported no native-static-libs for {}",
            manifest.display()
        )
    })?;
    Ok(RustLibrary {
        archive,
        link_flags,
    })
}

/// The app link's share of rustc's `native-static-libs` flags, each library
/// once in first-seen order. `clang_rt.*` is left out: rustc names it without
/// the toolchain directory that holds it, and the clang driver `xcodebuild`
/// links the app with adds the platform's compiler runtime itself.
fn app_link_flags(flags: &str) -> String {
    let mut words = flags.split_whitespace();
    let mut kept: Vec<String> = Vec::new();
    while let Some(word) = words.next() {
        let flag = if word == "-framework" {
            let name = words
                .next()
                .expect("rustc names a framework after every -framework");
            format!("-framework {name}")
        } else if word.starts_with("-lclang_rt.") {
            continue;
        } else {
            word.to_owned()
        };
        if !kept.contains(&flag) {
            kept.push(flag);
        }
    }
    kept.join(" ")
}

/// What `xcodebuild build-for-testing` produced: the products root and the
/// `.xctestrun` describing the run inside it.
struct TestProducts {
    /// The build-products root (`Build/` and `Products/` live under it).
    /// Staging the whole directory keeps every path the `.xctestrun` baked in
    /// reachable at the same relative spot wherever it is run from.
    root: PathBuf,
    /// The `.xctestrun` `test-without-building` consumes.
    xctestrun: PathBuf,
}

/// Builds the app and its hosted test bundle around `library` with
/// `xcodebuild`, signed for `destination`.
///
/// Every run builds from clean: the project links the library through a build
/// setting, which Xcode does not track as a link input, so an incremental
/// build could keep a binary linked against an older library.
fn build_for_testing(
    root: &Path,
    destination: &impl Destination,
    library: &RustLibrary,
) -> Result<TestProducts> {
    info!(
        "{}",
        "Building and signing the app and test bundle..."
            .yellow()
            .bold()
    );
    let products = library
        .archive
        .parent()
        .expect("a cargo artifact path has a parent directory")
        .join("WaterKitTest-xcode");
    let build_dir = products.join("Products");

    let mut settings: Vec<OsString> = Vec::new();
    for (name, value) in [
        ("SYMROOT", products.join("Build").into_os_string()),
        ("OBJROOT", products.join("Intermediates").into_os_string()),
        ("CONFIGURATION_BUILD_DIR", build_dir.into_os_string()),
        (
            "WATERKIT_RUST_LIBRARY",
            library.archive.as_os_str().to_owned(),
        ),
        (
            "WATERKIT_RUST_LINK_FLAGS",
            OsString::from(&library.link_flags),
        ),
    ] {
        let mut setting = OsString::from(format!("{name}="));
        setting.push(value);
        settings.push(setting);
    }

    let specifier = destination.build_specifier()?;
    let status = Command::new("xcodebuild")
        .current_dir(root)
        .arg("-quiet")
        .arg("-project")
        .arg(root.join(PROJECT))
        .args(["-scheme", SCHEME, "-configuration", "Debug"])
        .args(["-sdk", destination.sdk()])
        .args(["-destination", &specifier])
        .args(destination.signing_arguments())
        .args(settings)
        .args(["clean", "build-for-testing"])
        .status()
        .context("Failed to run xcodebuild")?;
    if !status.success() {
        eyre::bail!("xcodebuild failed to build the harness app and test bundle");
    }

    Ok(TestProducts {
        xctestrun: find_xctestrun(&products)?,
        root: products,
    })
}

/// The single `.xctestrun` under `dir`, searched recursively.
fn find_xctestrun(dir: &Path) -> Result<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in
            std::fs::read_dir(&dir).with_context(|| format!("Failed to read {}", dir.display()))?
        {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension() == Some(std::ffi::OsStr::new("xctestrun")) {
                found.push(path);
            }
        }
    }
    match found.as_slice() {
        [xctestrun] => Ok(xctestrun.clone()),
        [] => eyre::bail!("xcodebuild produced no .xctestrun under {}", dir.display()),
        many => eyre::bail!(
            "xcodebuild produced several .xctestrun files under {}: {many:?}",
            dir.display()
        ),
    }
}

/// The arguments of `xcodebuild test-without-building` for `xctestrun` on
/// `specifier`.
/// `env` arguments that run `xcodebuild test-without-building` with the
/// harness's interactive switch in the test host's environment: `xcodebuild`
/// hands each `TEST_RUNNER_`-prefixed variable to the test process without
/// the prefix. Going through `env` carries it over SSH as well.
///
/// `app_id_prefix_env` names the App ID prefix the app is signed with, so the
/// suite can address its `keychain-access-groups` entitlement.
fn test_without_building_args<'a>(
    xctestrun: &'a str,
    specifier: &'a str,
    interactive: bool,
    app_id_prefix_env: &'a str,
) -> Vec<&'a str> {
    vec![
        app_id_prefix_env,
        if interactive {
            "TEST_RUNNER_WATERKIT_TEST_INTERACTIVE=1"
        } else {
            "TEST_RUNNER_WATERKIT_TEST_INTERACTIVE=0"
        },
        "xcodebuild",
        "test-without-building",
        "-xctestrun",
        xctestrun,
        "-destination",
        specifier,
    ]
}

/// Runs `command`, bounded by [`RUN_TIMEOUT`], with its output bridged to this
/// terminal, and fails when it exits unsuccessfully.
fn run_xcodebuild_test(mut command: Command, description: &str) -> Result<()> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let output = run_with_timeout(command, RUN_TIMEOUT, description)?;
    if !output.status.success() {
        eyre::bail!(
            "xcodebuild could not {description} (exit {}); its output is printed above",
            output.status
        );
    }
    Ok(())
}

/// Where the harness app runs.
trait Destination {
    /// The Rust target triple the harness library is built for.
    fn rust_target(&self) -> &'static str;

    /// The SDK `xcodebuild` builds the app against.
    fn sdk(&self) -> &'static str;

    /// The `xcodebuild` arguments that sign the app and test bundle for this
    /// destination.
    fn signing_arguments(&self) -> Vec<String>;

    /// The `xcodebuild -destination` specifier of the machine the suite runs
    /// on.
    fn specifier(&self) -> Result<String>;

    /// `TEST_RUNNER_WATERKIT_TEST_APP_ID_PREFIX=<prefix>`: the App ID prefix
    /// the app is signed with on this destination.
    fn app_id_prefix_env(&self) -> String;

    /// The `xcodebuild -destination` specifier the app and test bundle are
    /// built for on this Mac.
    fn build_specifier(&self) -> Result<String> {
        self.specifier()
    }

    /// Prepares, before the test run, what its cases need.
    fn prepare(&self, feature: &str, products: &TestProducts) -> Result<()>;

    /// Runs the test bundle on the destination for `feature`.
    fn run_tests(&self, feature: &str, interactive: bool, products: &TestProducts) -> Result<()>;

    /// Reads the report the test wrote into the app's data container.
    fn report(&self) -> Result<String>;
}

/// A simulator device as `simctl list` reports it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
struct SimulatorDevice {
    udid: String,
    name: String,
    state: String,
    /// The runtime identifier `simctl` files the device under; filled in from
    /// the list's keys.
    #[serde(skip)]
    runtime: String,
}

impl SimulatorDevice {
    fn is_booted(&self) -> bool {
        self.state == "Booted"
    }

    fn is_ios(&self) -> bool {
        self.runtime.contains(".iOS-")
    }
}

/// The JSON `simctl list --json devices` prints: devices grouped by runtime.
#[derive(serde::Deserialize)]
struct SimctlList {
    devices: BTreeMap<String, Vec<SimulatorDevice>>,
}

impl SimctlList {
    fn parse(json: &[u8]) -> Result<Vec<SimulatorDevice>> {
        let list: Self = serde_json::from_slice(json).context("simctl printed unexpected JSON")?;
        Ok(list
            .devices
            .into_iter()
            .flat_map(|(runtime, devices)| {
                devices.into_iter().map(move |device| SimulatorDevice {
                    runtime: runtime.clone(),
                    ..device
                })
            })
            .collect())
    }
}

/// Every simulator device `simctl` knows.
fn simulators() -> Result<Vec<SimulatorDevice>> {
    let output = Command::new("xcrun")
        .args(["simctl", "list", "--json", "devices"])
        .output()
        .context("Failed to list simulators")?;
    if !output.status.success() {
        eyre::bail!(
            "simctl list devices failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    SimctlList::parse(&output.stdout)
}

/// How many lines of `CoreSimulator.log` a diagnostic report carries.
const CORE_SIMULATOR_LOG_LINES: usize = 200;

/// How many of a device's newest log files a diagnostic report carries.
const DEVICE_LOG_FILES: usize = 5;

/// How many trailing lines of each of those files a report carries.
const DEVICE_LOG_FILE_LINES: usize = 40;

/// What the harness could learn about why a simulator is not booted. What it
/// could not read is recorded with the reason, never dropped, so the report
/// can always accompany the original failure.
struct Diagnostics {
    /// Every iOS device `simctl` lists.
    devices: Vec<SimulatorDevice>,
    /// The tail of `CoreSimulator.log`, or why it could not be read.
    core_simulator_log: Result<Vec<String>, String>,
    /// The newest files of each iOS device that is not booted.
    device_logs: Vec<DeviceLogs>,
}

/// The newest log files of one device under `~/Library/Logs/CoreSimulator`.
struct DeviceLogs {
    device: SimulatorDevice,
    /// `None` when the device has no log directory.
    files: Result<Option<Vec<LogFile>>, String>,
}

/// A device log file and the tail of its content.
struct LogFile {
    name: String,
    age: Duration,
    /// `None` when the file is not text (a compressed rotation, say).
    tail: Option<Vec<String>>,
}

impl Diagnostics {
    fn gather(devices: &[SimulatorDevice]) -> Self {
        let devices: Vec<_> = devices
            .iter()
            .filter(|device| device.is_ios())
            .cloned()
            .collect();
        let logs = std::env::home_dir()
            .ok_or_else(|| "the home directory is unknown".to_owned())
            .map(|home| home.join("Library/Logs/CoreSimulator"));
        let core_simulator_log = logs.as_ref().map_err(Clone::clone).and_then(|logs| {
            let path = logs.join("CoreSimulator.log");
            read_tail(&path, CORE_SIMULATOR_LOG_LINES)
                .map_err(|error| format!("{} is missing or unreadable: {error}", path.display()))
        });
        let device_logs = devices
            .iter()
            .filter(|device| !device.is_booted())
            .map(|device| DeviceLogs {
                device: device.clone(),
                files: logs.as_ref().map_err(Clone::clone).and_then(|logs| {
                    let dir = logs.join(&device.udid);
                    newest_files(&dir)
                        .map_err(|error| format!("{} is unreadable: {error}", dir.display()))
                }),
            })
            .collect();
        Self {
            devices,
            core_simulator_log,
            device_logs,
        }
    }
}

/// The last `count` lines of the file at `path`.
fn read_tail(path: &Path, count: usize) -> std::io::Result<Vec<String>> {
    let content = std::fs::read(path)?;
    Ok(tail_lines(&String::from_utf8_lossy(&content), count))
}

/// The last `count` lines of `text`.
fn tail_lines(text: &str, count: usize) -> Vec<String> {
    let lines: Vec<_> = text.lines().collect();
    lines[lines.len().saturating_sub(count)..]
        .iter()
        .map(|line| (*line).to_owned())
        .collect()
}

/// The newest [`DEVICE_LOG_FILES`] files in `dir`, newest first, or `None`
/// when `dir` does not exist.
fn newest_files(dir: &Path) -> std::io::Result<Option<Vec<LogFile>>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if metadata.is_file() {
            files.push((metadata.modified()?, entry.path()));
        }
    }
    files.sort_by(|a, b| b.cmp(a));
    files.truncate(DEVICE_LOG_FILES);
    let now = SystemTime::now();
    files
        .into_iter()
        .map(|(modified, path)| {
            Ok(LogFile {
                name: path
                    .file_name()
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned()),
                age: now.duration_since(modified).unwrap_or_default(),
                tail: std::str::from_utf8(&std::fs::read(&path)?)
                    .ok()
                    .map(|text| tail_lines(text, DEVICE_LOG_FILE_LINES)),
            })
        })
        .collect::<std::io::Result<_>>()
        .map(Some)
}

impl fmt::Display for Diagnostics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "iOS simulators simctl lists ({}):", self.devices.len())?;
        for device in &self.devices {
            writeln!(
                f,
                "  {} {:?} {} {}",
                device.udid, device.name, device.runtime, device.state
            )?;
        }
        match &self.core_simulator_log {
            Ok(lines) => {
                writeln!(f, "\nlast {} lines of CoreSimulator.log:", lines.len())?;
                for line in lines {
                    writeln!(f, "  {line}")?;
                }
            }
            Err(reason) => writeln!(f, "\nCoreSimulator.log: {reason}")?,
        }
        for logs in &self.device_logs {
            let device = &logs.device;
            write!(
                f,
                "\nlogs of {} {:?} ({}): ",
                device.udid, device.name, device.state
            )?;
            match &logs.files {
                Ok(None) => writeln!(f, "no log directory")?,
                Ok(Some(files)) if files.is_empty() => writeln!(f, "log directory is empty")?,
                Ok(Some(files)) => {
                    writeln!(f, "newest {} files, newest first", files.len())?;
                    for file in files {
                        write!(f, "  {} (modified {}s ago)", file.name, file.age.as_secs())?;
                        match &file.tail {
                            Some(lines) => {
                                writeln!(f, ":")?;
                                for line in lines {
                                    writeln!(f, "    {line}")?;
                                }
                            }
                            None => writeln!(f, ": not text, content omitted")?,
                        }
                    }
                }
                Err(reason) => writeln!(f, "{reason}")?,
            }
        }
        Ok(())
    }
}

/// Outcome of resolving which simulator to run on from `simctl`'s device list
/// and an optional pinned UDID.
#[derive(Debug, PartialEq, Eq)]
enum SelectedSimulator<'a> {
    /// Target simulator is already booted.
    Booted(&'a SimulatorDevice),
    /// Pinned simulator exists, but left the `Booted` state and must be
    /// re-booted before running.
    NeedsBoot(&'a SimulatorDevice),
}

/// Resolves the target simulator from `devices` and an optional `pinned_udid`.
fn select_simulator<'a>(
    devices: &'a [SimulatorDevice],
    pinned_udid: Option<&str>,
) -> Result<SelectedSimulator<'a>> {
    if let Some(udid) = pinned_udid {
        let device = devices
            .iter()
            .find(|device| device.udid == udid)
            .ok_or_else(|| {
                eyre::eyre!(
                    "pinned simulator {udid} (from {SIMULATOR_UDID_ENV}) does not exist\n\n{}",
                    Diagnostics::gather(devices)
                )
            })?;
        return if device.is_booted() {
            Ok(SelectedSimulator::Booted(device))
        } else {
            Ok(SelectedSimulator::NeedsBoot(device))
        };
    }

    let booted: Vec<_> = devices.iter().filter(|device| device.is_booted()).collect();
    match booted.as_slice() {
        [device] => Ok(SelectedSimulator::Booted(device)),
        [] => eyre::bail!(
            "no simulator is booted; boot one first\n\n{}",
            Diagnostics::gather(devices)
        ),
        many => eyre::bail!(
            "more than one simulator is booted ({}); keep exactly one booted or set \
             {SIMULATOR_UDID_ENV}",
            many.iter()
                .map(|device| device.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Whether `simctl` stderr indicates the simulator daemon or `launchd_sim`
/// died or shut down underneath the command.
fn is_simulator_ipc_crash(stderr: &str) -> bool {
    stderr.contains("NSMachErrorDomain")
        || stderr.contains("(ipc/mig) server died")
        || stderr.contains("No devices are booted")
        || stderr.contains("current state: Shutdown")
}

/// The simulator the suite runs on, selected by UDID. `xcodebuild test` needs
/// an unambiguous destination, so either `WATERKIT_SIMULATOR_UDID` pins one or
/// exactly one simulator is booted when the run starts.
struct Simulator {
    udid: String,
}

impl Simulator {
    /// Selects the simulator pinned by `WATERKIT_SIMULATOR_UDID`, or the one
    /// simulator that is booted now, before the build starts.
    fn select() -> Result<Self> {
        let pinned_udid = std::env::var(SIMULATOR_UDID_ENV)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let devices = simulators()?;
        match select_simulator(&devices, pinned_udid.as_deref())? {
            SelectedSimulator::Booted(device) => Ok(Self {
                udid: device.udid.clone(),
            }),
            SelectedSimulator::NeedsBoot(device) => {
                warn!(
                    "pinned simulator {} ({}) is {} before the harness started; re-booting it\n\n{}",
                    device.name,
                    device.udid,
                    device.state,
                    Diagnostics::gather(&devices)
                );
                let simulator = Self {
                    udid: device.udid.clone(),
                };
                simulator.boot_and_wait(&device.state)?;
                Ok(simulator)
            }
        }
    }

    /// Collects current simulator diagnostics, preserving any `simctl list`
    /// error as text so boot failures always carry context.
    fn current_diagnostics() -> String {
        simulators().map_or_else(
            |error| format!("simctl list failed: {error:#}"),
            |devices| Diagnostics::gather(&devices).to_string(),
        )
    }

    /// Boots this simulator (unless already booting) and waits for
    /// `simctl bootstatus -b` to confirm it is ready.
    fn boot_and_wait(&self, current_state: &str) -> Result<()> {
        if current_state != "Booted" && current_state != "Booting" {
            let mut boot = Command::new("xcrun");
            boot.args(["simctl", "boot", &self.udid])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let output = run_with_timeout(boot, SIMULATOR_BOOT_TIMEOUT, "boot the iOS simulator")?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if !stderr.contains("current state: Booted")
                    && !stderr.contains("current state: Booting")
                {
                    eyre::bail!(
                        "simctl boot {} failed: {}\n\n{}",
                        self.udid,
                        stderr.trim(),
                        Self::current_diagnostics()
                    );
                }
            }
        }

        let mut status = Command::new("xcrun");
        status
            .args(["simctl", "bootstatus", &self.udid, "-b"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = run_with_timeout(
            status,
            SIMULATOR_BOOT_TIMEOUT,
            "wait for the iOS simulator to finish booting",
        )?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            eyre::bail!(
                "simctl bootstatus {} -b failed: {}\n\n{}",
                self.udid,
                stderr.trim(),
                Self::current_diagnostics()
            );
        }

        let devices = simulators()?;
        let device = devices
            .iter()
            .find(|device| device.udid == self.udid)
            .ok_or_else(|| {
                eyre::eyre!(
                    "simulator {} no longer exists after boot\n\n{}",
                    self.udid,
                    Diagnostics::gather(&devices)
                )
            })?;
        if !device.is_booted() {
            eyre::bail!(
                "simulator {} ({}) is still {} after simctl bootstatus -b\n\n{}",
                device.name,
                self.udid,
                device.state,
                Diagnostics::gather(&devices)
            );
        }
        info!(
            "Simulator {} ({}) is booted and ready",
            device.name, self.udid
        );
        Ok(())
    }

    /// Ensures the selected simulator is booted, logging full diagnostics and
    /// re-booting it if `CoreSimulator` shut it down underneath the build.
    fn ensure_booted(&self) -> Result<()> {
        let devices = simulators()?;
        let device = devices
            .iter()
            .find(|device| device.udid == self.udid)
            .ok_or_else(|| {
                eyre::eyre!(
                    "simulator {} no longer exists\n\n{}",
                    self.udid,
                    Diagnostics::gather(&devices)
                )
            })?;
        if device.is_booted() {
            return Ok(());
        }
        warn!(
            "simulator {} ({}) left the Booted state and is now {}; re-booting it\n\n{}",
            device.name,
            self.udid,
            device.state,
            Diagnostics::gather(&devices)
        );
        self.boot_and_wait(&device.state)
    }

    /// Installs `app` on the simulator, returning stderr on failure.
    fn run_install(&self, app: &Path) -> Result<std::process::Output> {
        let mut command = Command::new("xcrun");
        command
            .args(["simctl", "install", &self.udid])
            .arg(app)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        run_with_timeout(command, SIMULATOR_BOOT_TIMEOUT, "install the harness app")
    }

    /// The path of the harness app's data container on the simulator, while
    /// the app is installed.
    fn app_data_container(&self) -> Result<PathBuf> {
        let output = Command::new("xcrun")
            .args(["simctl", "get_app_container", &self.udid, BUNDLE_ID, "data"])
            .output()
            .context("Failed to query the iOS app data container")?;
        if !output.status.success() {
            eyre::bail!(
                "simctl get_app_container failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let container = String::from_utf8(output.stdout)
            .context("iOS app data container path was not valid UTF-8")?;
        Ok(PathBuf::from(container.trim()))
    }
}

impl Destination for Simulator {
    fn rust_target(&self) -> &'static str {
        "aarch64-apple-ios-sim"
    }

    fn sdk(&self) -> &'static str {
        "iphonesimulator"
    }

    /// None: Xcode signs a simulator build ad hoc and embeds its entitlements
    /// in the binary's `__entitlements` section, where the simulator reads
    /// them, rather than in the signature.
    fn signing_arguments(&self) -> Vec<String> {
        Vec::new()
    }

    /// The ad hoc prefix of the simulator entitlements'
    /// `application-identifier`.
    fn app_id_prefix_env(&self) -> String {
        "TEST_RUNNER_WATERKIT_TEST_APP_ID_PREFIX=WATERKIT".to_owned()
    }

    fn specifier(&self) -> Result<String> {
        self.ensure_booted()?;
        Ok(format!("platform=iOS Simulator,id={}", self.udid))
    }

    /// Grants the TCC permissions the harness can set without the system
    /// prompt, then plants a deterministic simulated location so
    /// `Location::get()` has a fix to return. Notification authorization is
    /// not a `simctl privacy` service, so that case skips instead.
    ///
    /// The grants are keyed by the app's bundle identifier, so the app is
    /// installed first: a grant made before the install would not survive
    /// `test-without-building` replacing it. A stale report from an earlier
    /// run is removed so only this run's file can come back.
    fn prepare(&self, feature: &str, products: &TestProducts) -> Result<()> {
        self.ensure_booted()?;
        let app = products.root.join("Products/WaterKitTest.app");
        let output = self.run_install(&app)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let devices = simulators()?;
            let left_booted = devices
                .iter()
                .find(|device| device.udid == self.udid)
                .is_none_or(|device| !device.is_booted());
            if left_booted || is_simulator_ipc_crash(&stderr) {
                warn!(
                    "simctl install {} failed because simulator {} lost its session ({}); \
                     re-booting and retrying once\n\n{}",
                    app.display(),
                    self.udid,
                    stderr.trim(),
                    Diagnostics::gather(&devices)
                );
                if !left_booted {
                    let _ = Command::new("xcrun")
                        .args(["simctl", "shutdown", &self.udid])
                        .status();
                }
                self.boot_and_wait("Shutdown")?;
                let retry = self.run_install(&app)?;
                if !retry.status.success() {
                    let retry_stderr = String::from_utf8_lossy(&retry.stderr);
                    let retry_devices = simulators()?;
                    eyre::bail!(
                        "simctl install {} failed after re-booting {}: {}\n\n{}",
                        app.display(),
                        self.udid,
                        retry_stderr.trim(),
                        Diagnostics::gather(&retry_devices)
                    );
                }
            } else {
                eyre::bail!(
                    "simctl install {} failed: {}\n\n{}",
                    app.display(),
                    stderr.trim(),
                    Diagnostics::gather(&devices)
                );
            }
        }

        if matches!(feature, "full" | "location" | "permission") {
            for service in ["location", "location-always"] {
                let status = Command::new("xcrun")
                    .args(["simctl", "privacy", &self.udid, "grant", service, BUNDLE_ID])
                    .status()
                    .context("Failed to grant simulator privacy permission")?;
                if !status.success() {
                    eyre::bail!("simctl privacy grant {service} failed");
                }
            }

            let status = Command::new("xcrun")
                .args(["simctl", "location", &self.udid, "set", "37.3349,-122.0090"])
                .status()
                .context("Failed to set simulated location")?;
            if !status.success() {
                eyre::bail!("simctl location set failed");
            }
        }

        if let Ok(container) = self.app_data_container() {
            let _ = std::fs::remove_file(container.join(REPORT_PATH));
        }
        Ok(())
    }

    fn run_tests(&self, feature: &str, interactive: bool, products: &TestProducts) -> Result<()> {
        let specifier = self.specifier()?;
        let app_id_prefix_env = self.app_id_prefix_env();
        let xctestrun = products.xctestrun.to_str().ok_or_else(|| {
            eyre::eyre!(
                "xctestrun path {} is not valid UTF-8",
                products.xctestrun.display()
            )
        })?;

        // An app's payments are bound to the StoreKit Test environment only
        // when its StoreKit client first registers at launch, and creating an
        // `SKTestSession` later in the same process does not rebind them — so
        // the persisted Octane configuration must exist before the suite's
        // app process starts. On a fresh simulator it does not: the
        // registration test runs first in its own launch, where
        // `store_test_begin`'s session writes the configuration, and the
        // suite's later launch then binds to it.
        if matches!(feature, "full" | "store") {
            let mut args =
                test_without_building_args(xctestrun, &specifier, interactive, &app_id_prefix_env);
            args.push("-only-testing:WaterKitTestTests/StoreKitEnvironmentTests");
            let mut command = Command::new("env");
            command.args(args);
            run_xcodebuild_test(command, "register the StoreKit Test environment")?;
        }

        let mut args =
            test_without_building_args(xctestrun, &specifier, interactive, &app_id_prefix_env);
        args.push("-only-testing:WaterKitTestTests/WaterKitTestTests");
        let mut command = Command::new("env");
        command.args(args);
        run_xcodebuild_test(command, "run the harness suite on the simulator")
    }

    fn report(&self) -> Result<String> {
        let report = self.app_data_container()?.join(REPORT_PATH);
        std::fs::read_to_string(&report)
            .with_context(|| format!("The iOS test did not write {}", report.display()))
    }
}

/// A paired physical device, reached through `devicectl` and `xcodebuild` on
/// `host`.
struct Device<H> {
    /// UDID or name of the device.
    id: String,
    /// Development team that signs the app.
    team: String,
    /// The Mac the device is attached to.
    host: H,
}

impl<H: DeviceHost> Device<H> {
    /// Runs `xcrun devicectl <args>` on the device's Mac, bounded by
    /// `timeout`, with its output bridged to this terminal.
    fn devicectl(&self, args: &[&str], timeout: Duration, description: &str) -> Result<()> {
        let mut command = self
            .host
            .command("xcrun", &[&["devicectl"], args].concat())?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        let output = run_with_timeout(command, timeout, description)?;
        if !output.status.success() {
            eyre::bail!(
                "devicectl could not {description} (exit {}); its error is printed above",
                output.status
            );
        }
        Ok(())
    }
}

/// How long a `devicectl` step may take.
const DEVICECTL_TIMEOUT: Duration = Duration::from_secs(120);

impl<H: DeviceHost> Destination for Device<H> {
    fn rust_target(&self) -> &'static str {
        "aarch64-apple-ios"
    }

    fn sdk(&self) -> &'static str {
        "iphoneos"
    }

    /// Automatic provisioning: `xcodebuild` registers the App ID, creates or
    /// renews the development profile for the team, and signs with it.
    fn signing_arguments(&self) -> Vec<String> {
        vec![
            "-allowProvisioningUpdates".to_owned(),
            format!("DEVELOPMENT_TEAM={}", self.team),
        ]
    }

    /// Automatic provisioning prefixes the App ID with the team ID.
    fn app_id_prefix_env(&self) -> String {
        format!("TEST_RUNNER_WATERKIT_TEST_APP_ID_PREFIX={}", self.team)
    }

    fn specifier(&self) -> Result<String> {
        // `xcodebuild -destination` names a device by UDID or by name.
        let key =
            if self.id.len() >= 25 && self.id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
                "id"
            } else {
                "name"
            };
        Ok(format!("platform=iOS,{key}={}", self.id))
    }

    /// A device attached to another Mac is not a destination here, so the
    /// build targets any iOS device; the team's provisioning profile already
    /// lists the registered device.
    fn build_specifier(&self) -> Result<String> {
        if H::ATTACHED_HERE {
            self.specifier()
        } else {
            Ok("generic/platform=iOS".to_owned())
        }
    }

    /// Nothing can be granted from the host: iOS has no `simctl privacy` for a
    /// device, and its privacy permissions come only from the system prompt,
    /// answered on the device. The cases request what they need and report a
    /// denied or unanswered prompt; the answer persists until the app is
    /// deleted, so it is needed once per device.
    fn prepare(&self, feature: &str, _products: &TestProducts) -> Result<()> {
        if matches!(feature, "full" | "camera") {
            info!(
                "Camera access on a device is granted only by answering the system prompt on the \
                 device. If this app has not been allowed yet, the prompt appears during the run: \
                 tap Allow on the device."
            );
        }
        Ok(())
    }

    fn run_tests(&self, _feature: &str, interactive: bool, products: &TestProducts) -> Result<()> {
        self.host.test_without_building(
            products,
            &self.specifier()?,
            interactive,
            &self.app_id_prefix_env(),
        )
    }

    fn report(&self) -> Result<String> {
        let destination = self.host.report_destination();
        self.devicectl(
            &[
                "device",
                "copy",
                "from",
                "--device",
                &self.id,
                "--domain-type",
                "appDataContainer",
                "--domain-identifier",
                BUNDLE_ID,
                "--source",
                REPORT_PATH,
                "--destination",
                &destination,
            ],
            DEVICECTL_TIMEOUT,
            "copy the test report out of the app container",
        )?;
        self.host.read(&destination)
    }
}

/// The Mac a device is attached to.
trait DeviceHost {
    /// Whether that Mac is this one, where the build runs.
    const ATTACHED_HERE: bool;

    /// A command that runs `program <args>` on that Mac.
    fn command(&self, program: &str, args: &[&str]) -> Result<Command>;

    /// Makes `products` available on that Mac and returns the path of the
    /// `.xctestrun` there.
    fn stage(&self, products: &TestProducts) -> Result<String>;

    /// The path on that Mac where the test report is copied to.
    fn report_destination(&self) -> String;

    /// Reads a text file on that Mac.
    fn read(&self, path: &str) -> Result<String>;

    /// Runs the test bundle on the device through
    /// `xcodebuild test-without-building` on that Mac.
    fn test_without_building(
        &self,
        products: &TestProducts,
        specifier: &str,
        interactive: bool,
        app_id_prefix_env: &str,
    ) -> Result<()> {
        let xctestrun = self.stage(products)?;
        let mut args =
            test_without_building_args(&xctestrun, specifier, interactive, app_id_prefix_env);
        // Keep the environment-registration test out of the suite's launch:
        // it exists to seed the StoreKit Test environment in its own process
        // on the simulator, and must never run inside the suite itself.
        args.push("-only-testing:WaterKitTestTests/WaterKitTestTests");
        let command = self.command("env", &args)?;
        run_xcodebuild_test(command, "run the harness suite on the device")
    }
}

/// The device is attached to this Mac.
struct LocalHost {
    /// Directory for the reports copied off the device.
    work_dir: PathBuf,
}

impl DeviceHost for LocalHost {
    const ATTACHED_HERE: bool = true;

    fn command(&self, program: &str, args: &[&str]) -> Result<Command> {
        let mut command = Command::new(program);
        command.args(args);
        Ok(command)
    }

    /// Nothing to stage: the products are already on this Mac.
    fn stage(&self, products: &TestProducts) -> Result<String> {
        products
            .xctestrun
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| {
                eyre::eyre!(
                    "xctestrun path {} is not valid UTF-8",
                    products.xctestrun.display()
                )
            })
    }

    fn report_destination(&self) -> String {
        self.work_dir
            .join("waterkit-test-report.json")
            .to_string_lossy()
            .into_owned()
    }

    fn read(&self, path: &str) -> Result<String> {
        std::fs::read_to_string(path).with_context(|| format!("Failed to read {path}"))
    }
}

/// The device is attached to another Mac, reached over SSH.
///
/// SSH hands its command to the remote login shell as one string, so every
/// argument is single-quoted (see [`remote_word`]). A temporary directory on
/// that Mac holds the staged products and the copied report, and is removed
/// when the run ends.
struct SshHost {
    destination: String,
    work_dir: String,
}

impl SshHost {
    fn connect(destination: String) -> Result<Self> {
        if destination.starts_with('-') {
            eyre::bail!("SSH destination {destination:?} would be read as an ssh option");
        }
        let output = Command::new("ssh")
            .arg(&destination)
            .args(["mktemp", "-d", "-t", "waterkit-test"])
            .output()
            .with_context(|| format!("Failed to run ssh {destination}"))?;
        if !output.status.success() {
            eyre::bail!(
                "Could not create a work directory on {destination}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let work_dir = String::from_utf8(output.stdout)
            .context("Remote mktemp printed a path that is not valid UTF-8")?
            .trim()
            .to_owned();
        Ok(Self {
            destination,
            work_dir,
        })
    }

    fn ssh_command(&self, words: &[&str]) -> Result<Command> {
        let mut command = Command::new("ssh");
        command.arg(&self.destination);
        for word in words {
            command.arg(remote_word(word)?);
        }
        Ok(command)
    }
}

impl DeviceHost for SshHost {
    const ATTACHED_HERE: bool = false;

    fn command(&self, program: &str, args: &[&str]) -> Result<Command> {
        self.ssh_command(&[&[program], args].concat())
    }

    /// `scp`s the products root over and rewrites the `.xctestrun` to it: the
    /// plist bakes in the absolute build paths, so every occurrence of the
    /// local root is replaced by the staged one.
    fn stage(&self, products: &TestProducts) -> Result<String> {
        let name = products
            .root
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                eyre::eyre!(
                    "Products path {} has no UTF-8 file name",
                    products.root.display()
                )
            })?;
        // scp addresses the remote path itself (over SFTP), so the path goes
        // unquoted; it is the `mktemp` path, which contains no shell syntax.
        let target = format!("{}:{}", self.destination, self.work_dir);
        let status = Command::new("scp")
            .args(["-rq"])
            .arg(&products.root)
            .arg(&target)
            .status()
            .context("Failed to run scp")?;
        if !status.success() {
            eyre::bail!(
                "scp could not copy {} to {}",
                products.root.display(),
                self.destination
            );
        }
        let staged = format!("{}/{name}", self.work_dir);
        let xctestrun = products
            .xctestrun
            .strip_prefix(&products.root)
            .expect("the .xctestrun lives in the products directory");
        let xctestrun = format!("{staged}/{}", xctestrun.to_string_lossy());

        let local = products.root.to_str().ok_or_else(|| {
            eyre::eyre!(
                "Products path {} is not valid UTF-8",
                products.root.display()
            )
        })?;
        let mut relocate = self.ssh_command(&[
            "sed",
            "-i",
            "",
            "-e",
            &format!("s|{local}|{staged}|g"),
            &xctestrun,
        ])?;
        let output = relocate.output().context("Failed to run ssh")?;
        if !output.status.success() {
            eyre::bail!(
                "Could not rewrite {} on {}: {}",
                xctestrun,
                self.destination,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(xctestrun)
    }

    fn report_destination(&self) -> String {
        format!("{}/waterkit-test-report.json", self.work_dir)
    }

    fn read(&self, path: &str) -> Result<String> {
        let output = self
            .ssh_command(&["cat", path])?
            .output()
            .context("Failed to run ssh")?;
        if !output.status.success() {
            eyre::bail!(
                "Could not read {path} on {}: {}",
                self.destination,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        String::from_utf8(output.stdout).with_context(|| format!("{path} is not valid UTF-8"))
    }
}

impl Drop for SshHost {
    fn drop(&mut self) {
        let removed = self
            .ssh_command(&["rm", "-rf", &self.work_dir])
            .and_then(|mut command| command.status().context("Failed to run ssh"));
        match removed {
            Ok(status) if status.success() => {}
            Ok(status) => warn!(
                "Removing {} on {} failed with {status}",
                self.work_dir, self.destination
            ),
            Err(error) => warn!(
                "Removing {} on {} failed: {error:#}",
                self.work_dir, self.destination
            ),
        }
    }
}

/// Quotes `word` for the remote login shell.
///
/// Inside single quotes POSIX shells take every character literally, and so
/// does fish except for `\'` and `\\`. A word without `'` or `\` therefore
/// means the same to every shell a Mac may log in with; any other word is
/// rejected rather than quoted for one shell and misread by another.
fn remote_word(word: &str) -> Result<String> {
    if word.contains(['\'', '\\']) {
        eyre::bail!("{word:?} cannot be passed over SSH: it contains a quote or a backslash");
    }
    Ok(format!("'{word}'"))
}

#[cfg(test)]
mod tests {
    use super::{
        Diagnostics, SIMULATOR_UDID_ENV, SelectedSimulator, SimctlList, app_link_flags,
        is_simulator_ipc_crash, newest_files, read_tail, remote_word, select_simulator,
    };

    const LIST: &str = r#"{"devices": {
        "com.apple.CoreSimulator.SimRuntime.iOS-27-2": [
            {"udid": "A", "name": "iPhone 18 Pro", "state": "Shutdown", "isAvailable": true}
        ],
        "com.apple.CoreSimulator.SimRuntime.watchOS-27-0": [
            {"udid": "W", "name": "Watch", "state": "Shutdown"}
        ]}}"#;

    const MULTI_LIST: &str = r#"{"devices": {
        "com.apple.CoreSimulator.SimRuntime.iOS-27-2": [
            {"udid": "A", "name": "iPhone 18 Pro", "state": "Booted", "isAvailable": true},
            {"udid": "B", "name": "iPhone 18", "state": "Booted", "isAvailable": true}
        ]}}"#;

    #[test]
    fn parses_simctl_list() {
        let devices = SimctlList::parse(LIST.as_bytes()).unwrap();
        assert_eq!(devices.len(), 2);
        assert!(devices[0].is_ios() && !devices[1].is_ios());
        assert!(SimctlList::parse(b"{}").is_err());
        assert!(SimctlList::parse(br#"{"devices": {"r": [{"udid": "A"}]}}"#).is_err());
    }

    #[test]
    fn selects_pinned_simulator_in_booted_or_shutdown_state() {
        let devices = SimctlList::parse(LIST.as_bytes()).unwrap();
        assert_eq!(
            select_simulator(&devices, Some("A")).unwrap(),
            SelectedSimulator::NeedsBoot(&devices[0])
        );

        let multi = SimctlList::parse(MULTI_LIST.as_bytes()).unwrap();
        assert_eq!(
            select_simulator(&multi, Some("B")).unwrap(),
            SelectedSimulator::Booted(&multi[1])
        );

        let missing = select_simulator(&devices, Some("MISSING")).unwrap_err();
        let message = missing.to_string();
        assert!(message.contains("pinned simulator MISSING"), "{message}");
        assert!(message.contains(SIMULATOR_UDID_ENV), "{message}");
    }

    #[test]
    fn discovers_single_booted_simulator_without_pin() {
        let shutdown = SimctlList::parse(LIST.as_bytes()).unwrap();
        let none = select_simulator(&shutdown, None).unwrap_err().to_string();
        assert!(none.contains("no simulator is booted"), "{none}");

        let multi = SimctlList::parse(MULTI_LIST.as_bytes()).unwrap();
        let many = select_simulator(&multi, None).unwrap_err().to_string();
        assert!(many.contains("more than one simulator is booted"), "{many}");
        assert!(many.contains(SIMULATOR_UDID_ENV), "{many}");
    }

    #[test]
    fn detects_simulator_ipc_crash_messages() {
        assert!(is_simulator_ipc_crash(
            "An error was encountered processing the command (domain=NSMachErrorDomain, code=-308):\n\
             The operation couldn’t be completed. (Mach error -308 - (ipc/mig) server died)"
        ));
        assert!(is_simulator_ipc_crash("No devices are booted."));
        assert!(is_simulator_ipc_crash(
            "Unable to install in current state: Shutdown"
        ));
        assert!(!is_simulator_ipc_crash(
            "The bundle identifier is missing from Info.plist"
        ));
    }

    #[test]
    fn report_lists_ios_devices_and_records_unreadable_logs() {
        let devices = SimctlList::parse(LIST.as_bytes()).unwrap();
        let mut report = Diagnostics::gather(&devices);
        report.core_simulator_log = Err("gone".to_owned());
        let report = report.to_string();
        assert!(
            report.contains(
                "A \"iPhone 18 Pro\" com.apple.CoreSimulator.SimRuntime.iOS-27-2 Shutdown"
            )
        );
        assert!(!report.contains("Watch"));
        assert!(report.contains("CoreSimulator.log: gone"));
        assert!(report.contains("logs of A"));
    }

    #[test]
    fn reads_tails_and_newest_files() {
        let dir = std::env::temp_dir().join(format!("waterkit-ios-diag-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("log"), "1\n2\n3\n").unwrap();
        assert_eq!(read_tail(&dir.join("log"), 2).unwrap(), ["2", "3"]);
        assert!(read_tail(&dir.join("missing"), 2).is_err());
        let files = newest_files(&dir).unwrap().unwrap();
        assert_eq!(files[0].name, "log");
        assert!(newest_files(&dir.join("missing")).unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn quotes_remote_words() {
        assert_eq!(
            remote_word("Lexo\u{2019}s iPhone").unwrap(),
            "'Lexo\u{2019}s iPhone'"
        );
    }

    #[test]
    fn rejects_words_shells_quote_differently() {
        assert!(remote_word("it's").is_err());
        assert!(remote_word(r"a\b").is_err());
    }

    #[test]
    fn app_link_flags_drop_the_compiler_runtime_and_repeats() {
        assert_eq!(
            app_link_flags(
                "-lclang_rt.iossim -framework Foundation -lSystem -framework UIKit \
                 -lclang_rt.iossim -framework Foundation -lSystem -lobjc"
            ),
            "-framework Foundation -lSystem -framework UIKit -lobjc"
        );
    }
}
