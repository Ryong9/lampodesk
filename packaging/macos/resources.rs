// Use the exact libraries Cargo built for the programs in this bundle.
use lampodesk_icon::{png_in, Look, MACOS_SHARE};
use std::{env, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let iconset = PathBuf::from(env::args_os().nth(1).expect("iconset directory"));
    fs::create_dir(&iconset)?;
    for size in [16, 32, 128, 256, 512] {
        for (scale, suffix) in [(1, ""), (2, "@2x")] {
            fs::write(
                iconset.join(format!("icon_{size}x{size}{suffix}.png")),
                png_in(&Look::APP, size * scale, MACOS_SHARE)?,
            )?;
        }
    }
    println!("{}", lampodesk_buildinfo::VERSION);
    println!("{}", lampodesk_buildinfo::release());
    Ok(())
}
