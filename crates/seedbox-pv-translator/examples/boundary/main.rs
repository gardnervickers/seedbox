//! Guest-only launcher for the fixed-layout ARM64 boundary probe.
//! Decode a private copy of the template before making the new ELF executable.
#![forbid(unsafe_code)]

mod emit;

use emit::{translate, Layout, PAGE};
use std::{
    fs,
    io::{self, Write},
    os::unix::{fs::PermissionsExt, process::CommandExt},
    process::Command,
};

fn prepare(image: &mut [u8]) -> Result<(), &'static str> {
    // The Nix build checks .text starts at file offset 4096. Its entry
    // branches over seven assembler-derived offsets and lengths.
    let text = image.get_mut(PAGE as usize..).ok_or("missing text")?;
    let fields = text.get(4..32).ok_or("missing layout")?.as_chunks::<4>().0;
    let [source, len, done, table, syscall, bad_pc, rows] = fields else {
        return Err("invalid layout");
    };
    let source = u32::from_le_bytes(*source);
    let len = u32::from_le_bytes(*len);
    let layout = Layout {
        source,
        done: u32::from_le_bytes(*done),
        table: u32::from_le_bytes(*table),
        syscall: u32::from_le_bytes(*syscall),
        bad_pc: u32::from_le_bytes(*bad_pc),
    };
    let rows = u32::from_le_bytes(*rows) as usize;
    let start = source as usize;
    let input = text
        .get(start..start + len as usize)
        .ok_or("missing program")?;
    let output = translate(layout, input)?;
    if output.rows.len() > emit::CAP {
        return Err("row slot full");
    }

    let put = |text: &mut [u8], offset: usize, data: &[u8]| {
        text.get_mut(offset..offset + data.len())
            .ok_or("fixture slot out of bounds")?
            .copy_from_slice(data);
        Ok::<_, &'static str>(())
    };
    for (i, w) in output.code.iter().enumerate() {
        put(text, PAGE as usize + start + i * 4, &w.to_le_bytes())?;
    }
    for (i, target) in output.targets.iter().enumerate() {
        put(text, layout.table as usize + i * 4, &target.to_le_bytes())?;
    }
    put(text, rows, &(output.rows.len() as u32).to_le_bytes())?;
    for (i, row) in output.rows.iter().enumerate() {
        put(text, rows + 8 + i * 8, &row.bytes())?;
    }
    Ok(())
}

fn launch() -> io::Result<()> {
    let mut image = fs::read("/template")?;
    prepare(&mut image).map_err(io::Error::other)?;
    fs::File::create_new("/probe")?.write_all(&image)?;
    fs::set_permissions("/probe", fs::Permissions::from_mode(0o755))?;
    Err(Command::new("/probe").exec())
}

fn main() {
    if let Err(e) = launch() {
        eprintln!("BOUNDARY BOOT ERROR {e}");
        std::process::exit(1);
    }
}
