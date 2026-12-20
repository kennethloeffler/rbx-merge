use std::{
    fs,
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result};
use clap::{ArgAction, Parser, Subcommand, ValueEnum};
use rbx_merge::{
    Conflict, Diagnostic, Error as MergeError, FileInput, MergeSettings, Resolutions, Side,
    TextconvOptions, merge_files, textconv_to,
};

mod orphan;
mod setup;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TakeSide {
    Base,
    Ours,
    Theirs,
}

impl From<TakeSide> for Side {
    fn from(side: TakeSide) -> Self {
        match side {
            TakeSide::Base => Side::Base,
            TakeSide::Ours => Side::Ours,
            TakeSide::Theirs => Side::Theirs,
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "rbx-merge")]
#[command(about = "Semantic diff and three-way merge for Roblox files")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    Textconv {
        path: PathBuf,
        /// Render every property, including those at their class default and the
        /// volatile UniqueId. By default these are omitted to keep diffs small.
        #[arg(long)]
        all_properties: bool,
    },
    Merge {
        #[arg(long)]
        base: PathBuf,
        #[arg(long)]
        ours: PathBuf,
        #[arg(long)]
        theirs: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        path: Option<PathBuf>,
        /// Resolve every otherwise-unresolved conflict by taking this side.
        #[arg(long, value_enum)]
        take: Option<TakeSide>,
        /// Apply per-conflict choices from an edited conflict report file.
        #[arg(long)]
        resolutions: Option<PathBuf>,
        /// On conflict, write an editable conflict report to this path.
        #[arg(long)]
        conflicts_out: Option<PathBuf>,
        /// On conflict, stash base/ours/theirs and the report in this directory
        /// so the merge can be resolved later with `rbx-merge resolve`. Suitable
        /// for the Git merge driver, which discards its base/theirs temporaries.
        #[arg(long)]
        stash_dir: Option<PathBuf>,
    },
    /// Re-merge a conflict stashed by `merge --stash-dir`, applying the choices
    /// edited into its conflict report, and write the result to `--out`.
    Resolve {
        #[arg(long)]
        stash_dir: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    Diff {
        old: PathBuf,
        new: PathBuf,
        /// Render every property, including those at their class default and
        /// UniqueId. By default these are omitted to keep diffs small.
        #[arg(long)]
        all_properties: bool,
    },
    /// Configure the current clone to use the rbx-merge diff and merge drivers.
    /// Writes the driver definitions to Git config and a higher-precedence
    /// override into `.git/info/attributes`. Run once per clone.
    Install {
        /// Install machine-wide instead of for this clone: driver definitions
        /// go to `~/.gitconfig` and activation to Git's global attributes
        /// file (requires Git 2.43+). Any committed .gitattributes rule
        /// overrides it, so repos with the `binary` safe default still need a
        /// per-clone install.
        #[arg(long)]
        global: bool,
        /// The rbx-merge executable to invoke in the driver commands. Defaults
        /// to `rbx-merge` (resolved on PATH); shell-quoted as needed, so spaced
        /// paths are fine.
        #[arg(long, default_value = "rbx-merge")]
        driver_path: String,
        /// Use the plain merge driver instead of the default stash-based one.
        /// Conflict state will not survive Git discarding its temporaries, so
        /// `rbx-merge resolve` will not be available after a conflict.
        #[arg(long = "no-stash", action = ArgAction::SetFalse)]
        stash: bool,
        /// Also write the safe `binary` defaults into the repo's committed
        /// `.gitattributes` so collaborators fail safe until they run install.
        /// Per-repo by nature, so it cannot be combined with --global.
        #[arg(long, conflicts_with = "global")]
        write_gitattributes: bool,
    },
    /// Check whether this clone's diff/merge drivers are installed correctly and
    /// whether the committed `.gitattributes` is a safe default.
    Doctor,
    /// Remove what `install` wrote for this clone: the Git config entries, the
    /// `.git/info/attributes` override, and the `.rbxmerge/` ignore line. The
    /// committed `.gitattributes` safe default is left alone.
    Uninstall {
        /// Remove the machine-wide install (global config, global attributes,
        /// and the global `.rbxmerge/` ignore) instead of this clone's.
        #[arg(long)]
        global: bool,
    },
}

fn main() -> ExitCode {
    env_logger::init();

    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error:?}");
            ExitCode::from(1)
        }
    }
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();

    // Git drives these four as diff/merge drivers and can die (user cancels, the
    // pager quits, a GUI client kills its `git`) while we are still decoding —
    // before we have produced any output through which we would notice the
    // closed pipe. Guard them so an orphaned process stops instead of burning
    // CPU on a textconv or merge no one will read. install/doctor/uninstall
    // finish quickly and only touch config, so they are left unguarded.
    if matches!(
        cli.command,
        Command::Textconv { .. }
            | Command::Merge { .. }
            | Command::Resolve { .. }
            | Command::Diff { .. }
    ) {
        orphan::guard_against_orphaning();
    }

    match cli.command {
        Command::Textconv {
            path,
            all_properties,
        } => {
            let bytes =
                fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
            let options = TextconvOptions { all_properties };
            let stdout = io::stdout();
            let mut out = BufWriter::new(stdout.lock());
            let result = textconv_to(&bytes, Some(&path), &mut out, options);
            finish_stream(result, &mut out)
        }
        Command::Merge {
            base,
            ours,
            theirs,
            out,
            path,
            take,
            resolutions: resolutions_path,
            conflicts_out,
            stash_dir,
        } => {
            let base_bytes =
                fs::read(&base).with_context(|| format!("failed to read {}", base.display()))?;
            let ours_bytes =
                fs::read(&ours).with_context(|| format!("failed to read {}", ours.display()))?;
            let theirs_bytes = fs::read(&theirs)
                .with_context(|| format!("failed to read {}", theirs.display()))?;
            // The in-repo path carries the real extension; the %O/%A/%B temp
            // files passed by Git often do not, so it is the better format hint.
            let hint = path.as_deref().unwrap_or(out.as_path());

            // A bulk --take sets the default; a --resolutions file layers
            // per-conflict overrides on top of it.
            let mut resolutions = match take {
                Some(side) => Resolutions::take(side.into()),
                None => Resolutions::none(),
            };
            if let Some(file) = &resolutions_path {
                let text = fs::read_to_string(file)
                    .with_context(|| format!("failed to read {}", file.display()))?;
                resolutions = parse_resolutions(resolutions, &text).with_context(|| {
                    format!("failed to parse resolutions in {}", file.display())
                })?;
            }

            let report = merge_files(
                FileInput::new(&base_bytes).with_path_hint(hint),
                FileInput::new(&ours_bytes).with_path_hint(hint),
                FileInput::new(&theirs_bytes).with_path_hint(hint),
                MergeSettings {
                    resolutions,
                    ..Default::default()
                },
            )?;

            print_diagnostics(&report.diagnostics);

            match report.merged {
                Some(merged) if report.conflicts.is_empty() => {
                    fs::write(&out, merged)
                        .with_context(|| format!("failed to write {}", out.display()))?;
                    Ok(ExitCode::SUCCESS)
                }
                _ => {
                    print_conflicts(&report.conflicts);
                    if let Some(report_path) = &conflicts_out {
                        fs::write(report_path, write_conflict_report(&report.conflicts))
                            .with_context(|| {
                                format!("failed to write {}", report_path.display())
                            })?;
                        eprintln!(
                            "wrote conflict report to {}; edit `resolution` values and re-run with --resolutions {}",
                            report_path.display(),
                            report_path.display()
                        );
                    }
                    if let Some(dir) = &stash_dir {
                        stash_conflict(
                            dir,
                            &base_bytes,
                            &ours_bytes,
                            &theirs_bytes,
                            hint,
                            &report.conflicts,
                        )?;
                        // Suggest the in-repo path for --out, not Git's %A
                        // temporary, so the resolved file lands where it belongs.
                        eprintln!(
                            "stashed merge inputs to {}; edit {}/conflicts.txt then run: rbx-merge resolve --stash-dir {} --out {}",
                            dir.display(),
                            dir.display(),
                            dir.display(),
                            hint.display(),
                        );
                    }
                    Ok(ExitCode::from(1))
                }
            }
        }
        Command::Resolve { stash_dir, out } => run_resolve(&stash_dir, &out),
        Command::Diff {
            old,
            new,
            all_properties,
        } => {
            let old_bytes =
                fs::read(&old).with_context(|| format!("failed to read {}", old.display()))?;
            let new_bytes =
                fs::read(&new).with_context(|| format!("failed to read {}", new.display()))?;
            let options = TextconvOptions { all_properties };
            let stdout = io::stdout();
            let mut out = BufWriter::new(stdout.lock());
            let result = write_diff(&mut out, &old, &old_bytes, &new, &new_bytes, options);
            finish_stream(result, &mut out)
        }
        Command::Install {
            global,
            driver_path,
            stash,
            write_gitattributes,
        } => setup::install(&setup::InstallOptions {
            global,
            driver_path,
            stash,
            write_gitattributes,
        }),
        Command::Doctor => setup::doctor(),
        Command::Uninstall { global } => setup::uninstall(global),
    }
}

/// Stream a two-sided semantic diff (`textconv` of each side, with file headers).
/// The textconv output always ends in a newline, so the `+++` header lands on its
/// own line without an extra separator.
fn write_diff<W: Write>(
    out: &mut W,
    old: &Path,
    old_bytes: &[u8],
    new: &Path,
    new_bytes: &[u8],
    options: TextconvOptions,
) -> Result<(), MergeError> {
    writeln!(out, "--- {}", old.display())?;
    textconv_to(old_bytes, Some(old), out, options)?;
    writeln!(out, "+++ {}", new.display())?;
    textconv_to(new_bytes, Some(new), out, options)?;
    Ok(())
}

/// Flush a streamed command and turn the outcome into an exit code. A reader that
/// closed the pipe early — a pager, `head`, or Git itself — is not a failure;
/// stop quietly as conventional Unix filters do rather than reporting an error.
fn finish_stream<W: Write>(result: Result<(), MergeError>, out: &mut W) -> Result<ExitCode> {
    match result.and_then(|()| out.flush().map_err(MergeError::from)) {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(MergeError::Io(error)) if error.kind() == io::ErrorKind::BrokenPipe => {
            Ok(ExitCode::SUCCESS)
        }
        Err(error) => Err(error.into()),
    }
}

/// Write the three merge inputs, the path hint, and an editable conflict report
/// into `dir`, so a conflicted merge can be resolved after the caller's
/// temporary files (e.g. Git's %O/%B) are gone.
fn stash_conflict(
    dir: &Path,
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    hint: &Path,
    conflicts: &[Conflict],
) -> Result<()> {
    fs::create_dir_all(dir)
        .with_context(|| format!("failed to create stash dir {}", dir.display()))?;
    fs::write(dir.join("base"), base)?;
    fs::write(dir.join("ours"), ours)?;
    fs::write(dir.join("theirs"), theirs)?;
    fs::write(dir.join("path"), hint.to_string_lossy().as_bytes())?;
    fs::write(dir.join("conflicts.txt"), write_conflict_report(conflicts))?;
    Ok(())
}

/// Re-merge a stash, applying the choices edited into its conflict report.
fn run_resolve(dir: &Path, out: &Path) -> Result<ExitCode> {
    let read = |name: &str| {
        fs::read(dir.join(name))
            .with_context(|| format!("failed to read {}", dir.join(name).display()))
    };
    let base = read("base")?;
    let ours = read("ours")?;
    let theirs = read("theirs")?;
    let hint = fs::read_to_string(dir.join("path")).map(PathBuf::from).ok();
    let hint = hint.as_deref().unwrap_or(out);
    let report_text = fs::read_to_string(dir.join("conflicts.txt"))
        .with_context(|| format!("failed to read {}", dir.join("conflicts.txt").display()))?;
    let resolutions = parse_resolutions(Resolutions::none(), &report_text)?;

    let report = merge_files(
        FileInput::new(&base).with_path_hint(hint),
        FileInput::new(&ours).with_path_hint(hint),
        FileInput::new(&theirs).with_path_hint(hint),
        MergeSettings {
            resolutions,
            ..Default::default()
        },
    )?;
    print_diagnostics(&report.diagnostics);

    match report.merged {
        Some(merged) if report.conflicts.is_empty() => {
            fs::write(out, merged).with_context(|| format!("failed to write {}", out.display()))?;
            eprintln!("resolved; wrote {}", out.display());
            Ok(ExitCode::SUCCESS)
        }
        _ => {
            eprintln!("still conflicted after applying resolutions:");
            print_conflicts(&report.conflicts);
            Ok(ExitCode::from(1))
        }
    }
}

/// Render conflicts as an editable report: each block's `resolution` starts at
/// `unresolved` and the user changes it to `ours`, `theirs`, or `base`.
fn write_conflict_report(conflicts: &[Conflict]) -> String {
    let mut out = String::new();
    out.push_str("# rbx-merge conflict report\n");
    out.push_str("# Set `resolution` for each conflict to one of: ours, theirs, base\n");
    out.push_str("# Then re-run the same merge with --resolutions <this file>.\n");
    out.push_str("# For RefTarget and UniqueIdCollision the side is not used: any value\n");
    out.push_str("# applies the fix (drop the dangling reference / the duplicate UniqueId).\n\n");
    for conflict in conflicts {
        out.push_str("[[conflict]]\n");
        out.push_str(&format!("kind = {}\n", conflict.kind));
        out.push_str(&format!("path = {}\n", conflict.path));
        out.push_str(&format!(
            "property = {}\n",
            conflict.property.as_deref().unwrap_or("<none>")
        ));
        if let Some(value) = &conflict.base {
            out.push_str(&format!("base = {}\n", value.text));
        }
        if let Some(value) = &conflict.ours {
            out.push_str(&format!("ours = {}\n", value.text));
        }
        if let Some(value) = &conflict.theirs {
            out.push_str(&format!("theirs = {}\n", value.text));
        }
        out.push_str("resolution = unresolved\n\n");
    }
    out
}

/// Parse an edited conflict report, layering its per-conflict choices onto
/// `resolutions`. Lines other than `kind`/`path`/`property`/`resolution` (the
/// informational `base`/`ours`/`theirs` values and comments) are ignored.
fn parse_resolutions(mut resolutions: Resolutions, text: &str) -> Result<Resolutions> {
    for block in text.split("[[conflict]]").skip(1) {
        let mut kind = None;
        let mut path = None;
        let mut property = None;
        let mut side = None;
        for line in block.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "kind" => kind = value.parse().ok(),
                "path" => path = Some(value.to_owned()),
                "property" => {
                    property = (value != "<none>" && !value.is_empty()).then(|| value.to_owned())
                }
                "resolution" => side = parse_side(value),
                _ => {}
            }
        }
        if let (Some(kind), Some(path), Some(side)) = (kind, path, side) {
            resolutions = resolutions.resolve(kind, path, property, side);
        }
    }
    Ok(resolutions)
}

fn parse_side(value: &str) -> Option<Side> {
    match value {
        "ours" => Some(Side::Ours),
        "theirs" => Some(Side::Theirs),
        "base" => Some(Side::Base),
        _ => None,
    }
}

fn print_diagnostics(diagnostics: &[Diagnostic]) {
    for diagnostic in diagnostics {
        eprintln!(
            "diagnostic {:?} {}: {}{}",
            diagnostic.severity,
            diagnostic.code,
            diagnostic.message,
            diagnostic
                .path
                .as_deref()
                .map(|path| format!(" ({path})"))
                .unwrap_or_default(),
        );
    }
}

fn print_conflicts(conflicts: &[Conflict]) {
    eprintln!("semantic merge conflicts: {}", conflicts.len());
    for conflict in conflicts {
        eprintln!(
            "- kind={} path={} class={} name={} property={}",
            conflict.kind,
            conflict.path,
            conflict.class,
            conflict.name,
            conflict.property.as_deref().unwrap_or("<instance>")
        );
        if let Some(value) = &conflict.base {
            eprintln!("  base: {}", value.text);
        }
        if let Some(value) = &conflict.ours {
            eprintln!("  ours: {}", value.text);
        }
        if let Some(value) = &conflict.theirs {
            eprintln!("  theirs: {}", value.text);
        }
    }
}
