//! Snapshot a currently owned virtual source before upgrading its driver.
//! Reads native metadata and cached USB descriptors; never writes display state.
use dockcap::layout::native::{self, Binding};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() != 5 {
        return Err(
            "usage: save_layout REGISTRY_ID CONNECTOR OWNED_DISPLAY_ID OWNED_SERIAL EDID_PATH"
                .into(),
        );
    }
    let edid = std::fs::read(&args[4])?;
    let binding = Binding {
        id: args[2].parse()?,
        serial: args[3].parse()?,
        identity: native::dock_identity(args[0].parse()?, args[1].parse()?, &edid)?,
    };
    let path = native::default_path()?;
    native::save_current(&path, &binding)?;
    eprintln!(
        "Current observed display positions saved to {}; no display configuration changed",
        path.display()
    );
    Ok(())
}
