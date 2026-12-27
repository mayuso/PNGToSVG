use clap::Parser;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process;

use pngtosvg::{write_file_svg, write_png_bytes_svg};

fn has_png_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
}

fn has_lowercase_png_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext == "png")
}

/// When several PNG paths share the same `.svg` output (e.g. `foo.png` and
/// `foo.PNG` on a case-sensitive filesystem), pick one input and treat the
/// rest as failures so parallel workers never write the same file.
fn resolve_output_collisions(mut files: Vec<PathBuf>) -> (Vec<PathBuf>, usize) {
    let mut by_output: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for path in files.drain(..) {
        by_output
            .entry(path.with_extension("svg"))
            .or_default()
            .push(path);
    }

    let mut to_convert = Vec::with_capacity(by_output.len());
    let mut collision_failures = 0usize;

    for (output_path, mut sources) in by_output {
        if sources.len() == 1 {
            to_convert.push(sources.pop().expect("single source"));
            continue;
        }

        sources.sort();
        let winner_idx = sources
            .iter()
            .position(|path| has_lowercase_png_extension(path))
            .unwrap_or(0);
        let winner = sources.remove(winner_idx);
        for loser in sources {
            eprintln!(
                "Failed to convert {loser:?}: output path {output_path:?} \
                 is already used by {winner:?}"
            );
            collision_failures += 1;
        }
        to_convert.push(winner);
    }

    (to_convert, collision_failures)
}

#[derive(Parser)]
#[command(
    version,
    about,
    long_about = None,
    after_help = "Limits: a PNG whose decoded pixels need more than 512 MiB is rejected \
                  (about 134 million pixels for 8-bit RGBA, e.g. 11,585 x 11,585)."
)]
struct Cli {
    /// Input file or directory, or `-` to read a PNG from stdin.
    /// SVG output goes to stdout for `-`, or for a single file when stdout is
    /// redirected; otherwise an .svg is written next to each PNG.
    #[arg(default_value = ".")]
    input: PathBuf,

    /// Write the SVG to this file instead of next to the input; `-` means
    /// stdout. Only valid for a single file or stdin input.
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,
}

/// A PNG to convert: a file, or bytes read from stdin.
enum Input<'a> {
    File(&'a Path),
    Stdin(&'a [u8]),
}

/// Passes writes through to `inner` and records whether any failed, so a
/// write error can be reported apart from a decode error.
struct Tracked<W> {
    inner: W,
    failed: bool,
}

impl<W: Write> Write for Tracked<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let result = self.inner.write(buf);
        self.failed |= result.is_err();
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        let result = self.inner.flush();
        self.failed |= result.is_err();
        result
    }
}

/// A buffered file that is created on the first write, so a PNG that fails
/// to decode neither creates nor truncates its output file.
struct LazyFile<'a> {
    path: &'a Path,
    file: Option<BufWriter<File>>,
}

impl Write for LazyFile<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let file = match &mut self.file {
            Some(file) => file,
            None => self.file.insert(BufWriter::new(File::create(self.path)?)),
        };
        file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.as_mut().map_or(Ok(()), Write::flush)
    }
}

/// Converts `input` and streams the SVG to `output`, or to stdout when
/// `output` is `None` or `-`. On failure, returns a message for the user.
fn convert(input: &Input, output: Option<&Path>) -> Result<(), String> {
    fn run<W: Write>(input: &Input, out: W) -> Result<(), Box<dyn std::error::Error>> {
        match input {
            Input::File(path) => write_file_svg(path, out),
            Input::Stdin(bytes) => write_png_bytes_svg(bytes, out),
        }
    }

    let (result, write_failed, target) = match output {
        Some(path) if path.as_os_str() != "-" => {
            let mut sink = Tracked {
                inner: LazyFile { path, file: None },
                failed: false,
            };
            (run(input, &mut sink), sink.failed, format!("{path:?}"))
        }
        _ => {
            let mut sink = Tracked {
                inner: BufWriter::new(io::stdout().lock()),
                failed: false,
            };
            (run(input, &mut sink), sink.failed, "stdout".to_string())
        }
    };

    result.map_err(|e| {
        if write_failed {
            format!("Failed to write {target}: {e}")
        } else {
            match input {
                Input::File(path) => format!("Failed to convert {path:?}: {e}"),
                Input::Stdin(_) => format!("Failed to convert stdin: {e}"),
            }
        }
    })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Cli::parse();
    let input_path = args.input;
    let output = args.output;

    if input_path.as_os_str() == "-" {
        let mut png_bytes = Vec::new();
        io::stdin().read_to_end(&mut png_bytes)?;
        if let Err(message) = convert(&Input::Stdin(&png_bytes), output.as_deref()) {
            eprintln!("{message}");
            process::exit(1);
        }
        return Ok(());
    }

    if !input_path.exists() {
        eprintln!("Error: Path does not exist: {}", input_path.display());
        process::exit(1);
    }

    let files_to_process: Vec<PathBuf> = if input_path.is_file() {
        if !has_png_extension(&input_path) {
            eprintln!("Error: The provided file is not a PNG.");
            process::exit(1);
        }
        if output.is_some() || !io::stdout().is_terminal() {
            if let Err(message) = convert(&Input::File(&input_path), output.as_deref()) {
                eprintln!("{message}");
                process::exit(1);
            }
            return Ok(());
        }
        vec![input_path]
    } else if input_path.is_dir() {
        if output.is_some() {
            eprintln!("Error: --output cannot be used with a directory.");
            process::exit(1);
        }
        println!("Processing directory: {}", input_path.display());
        fs::read_dir(&input_path)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_file() && has_png_extension(path))
            .collect()
    } else {
        Vec::new()
    };

    let total_files = files_to_process.len();
    let (files_to_process, collision_failures) = resolve_output_collisions(files_to_process);

    let failures = collision_failures
        + files_to_process
            .par_iter()
            .filter(|path| {
                let output_path = path.with_extension("svg");

                println!("Converting {:?}...", path.file_name().unwrap_or_default());

                match convert(&Input::File(path), Some(&output_path)) {
                    Ok(()) => {
                        println!("Success: {:?}", output_path.file_name().unwrap_or_default());
                        false
                    }
                    Err(message) => {
                        eprintln!("{message}");
                        true
                    }
                }
            })
            .count();

    if failures > 0 {
        eprintln!("{failures} of {total_files} file(s) failed to convert.");
        process::exit(1);
    }

    Ok(())
}
