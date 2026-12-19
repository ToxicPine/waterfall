// Compile each PO once and embed it, so cargo run and installed builds use
// exactly the same translations without a runtime locale directory.
use std::{env, fs, io::Write, path::PathBuf, process::Command};

fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=po");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let mut catalogs = fs::File::create(out.join("catalogs.rs"))?;
    writeln!(catalogs, "&[")?;
    let mut paths = fs::read_dir("po")?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()?;
    paths.sort();
    for path in paths
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "po"))
    {
        let locale = path
            .file_stem()
            .unwrap()
            .to_str()
            .expect("UTF-8 locale name");
        let file = format!("{locale}.mo");
        let status = Command::new("msgfmt")
            .args(["--check", "-o"])
            .arg(out.join(&file))
            .arg(path)
            .status()
            .expect("msgfmt is required to build Waterfall (install GNU gettext)");
        assert!(
            status.success(),
            "invalid translation in {}",
            path.display()
        );
        writeln!(catalogs, "({locale:?}, include_bytes!({file:?}) as &[u8]),")?;
    }
    writeln!(catalogs, "]")
}
