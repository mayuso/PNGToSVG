use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

#[test]
fn single_file_uppercase_png_extension_converts() {
    let png_path = Path::new("tests/fixtures/images/Blue_Marble_2002_330_165.png");
    if !png_path.exists() {
        return;
    }

    let expected = pngtosvg::convert_file_to_svg(png_path).expect("convert fixture");

    let dir =
        std::env::temp_dir().join(format!("pngtosvg_uppercase_single_{}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let tmp_png = dir.join("image.PNG");
    fs::copy(png_path, &tmp_png).expect("copy fixture");

    let output = Command::new(env!("CARGO_BIN_EXE_pngtosvg"))
        .arg(&tmp_png)
        .arg("-o")
        .arg(dir.join("out.svg"))
        .stdin(Stdio::null())
        .output()
        .expect("run pngtosvg");

    let svg_path = dir.join("out.svg");
    let written = fs::read_to_string(&svg_path);
    fs::remove_dir_all(&dir).ok();

    assert!(
        output.status.success(),
        "pngtosvg should accept .PNG: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        written.expect("read output").replace("\r\n", "\n"),
        expected.replace("\r\n", "\n")
    );
}

#[test]
fn directory_includes_mixed_case_png_extensions() {
    let png_path = Path::new("tests/fixtures/images/Blue_Marble_2002_330_165.png");
    if !png_path.exists() {
        return;
    }

    let dir = std::env::temp_dir().join(format!("pngtosvg_uppercase_dir_{}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    fs::copy(png_path, dir.join("lower.png")).expect("copy lowercase");
    fs::copy(png_path, dir.join("UPPER.PNG")).expect("copy uppercase");
    fs::copy(png_path, dir.join("Mixed.PnG")).expect("copy mixed case");

    let output = Command::new(env!("CARGO_BIN_EXE_pngtosvg"))
        .arg(&dir)
        .stdin(Stdio::null())
        .output()
        .expect("run pngtosvg on directory");

    let lower_svg = dir.join("lower.svg").exists();
    let upper_svg = dir.join("UPPER.svg").exists();
    let mixed_svg = dir.join("Mixed.svg").exists();
    fs::remove_dir_all(&dir).ok();

    assert!(
        output.status.success(),
        "directory conversion failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(lower_svg, "expected lower.png to be converted");
    assert!(upper_svg, "expected UPPER.PNG to be converted");
    assert!(mixed_svg, "expected Mixed.PnG to be converted");
}
