use resvg::{tiny_skia, usvg};
use std::path::PathBuf;

fn main() {
    // The illustrations change size on every configure event. Rasterizing an SVG
    // for each new texture size on the UI thread makes interactive resizing stall.
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    for (name, scale) in [("record", 1.4), ("grooves", 2.0), ("stylus", 1.5)] {
        let path = format!("ui/{name}.svg");
        println!("cargo:rerun-if-changed={path}");
        let bytes = std::fs::read(path).unwrap();
        let tree = usvg::Tree::from_data(&bytes, &usvg::Options::default()).unwrap();
        let size = tree.size().scale_by(scale).unwrap().to_int_size();
        let mut pixels = tiny_skia::Pixmap::new(size.width(), size.height()).unwrap();
        resvg::render(
            &tree,
            tiny_skia::Transform::from_scale(scale, scale),
            &mut pixels.as_mut(),
        );
        pixels.save_png(out.join(format!("{name}.png"))).unwrap();
    }

    // Slint lists the generated PNGs among its inputs. Watching OUT_DIR would
    // trigger another full build even if the source files have not changed.
    let config = slint_build::CompilerConfiguration::new().with_include_paths(vec![out.clone()]);
    let source = std::env::current_dir().unwrap().join("ui/app-window.slint");
    let generated = out.join("app-window.rs");
    let inputs = slint_build::compile_with_output_path(source, &generated, config)
        .expect("Slint UI compilation failed");
    for path in inputs {
        if !path.starts_with(&out) {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    for option in [
        "STYLE",
        "FONT_SIZES",
        "SCALE_FACTOR",
        "ASSET_SECTION",
        "EMBED_RESOURCES",
        "EMIT_DEBUG_INFO",
        "LIVE_PREVIEW",
        "BUNDLE_TRANSLATIONS",
        "ENABLE_EXPERIMENTAL_FEATURES",
    ] {
        println!("cargo:rerun-if-env-changed=SLINT_{option}");
    }
    println!(
        "cargo:rustc-env=SLINT_INCLUDE_GENERATED={}",
        generated.display()
    );

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/icon.ico");
        res.compile().expect("failed to embed Windows resources");
    }
}
