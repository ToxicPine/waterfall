use anyhow::{Context, Result};
use serde_json::json;
use std::{env, fs, process::Command, time::Duration};
use waterfall::{
    backend::Backend,
    options::{self, Options},
};
#[test]
#[ignore = "requires headless umbriel environment (umbriel, grim, wtype, mousepad, galculator, tesseract)"]
fn umbriel_headless_overlay_input_multimonitor_and_noctalia() -> Result<()> {
    use std::{
        io::Write as _,
        os::unix::fs::FileTypeExt,
        path::{Path, PathBuf},
        process::Stdio,
        time::Instant,
    };

    use image::{DynamicImage, GrayImage, ImageFormat, Luma, RgbImage, imageops};
    use serde_json::Value;

    const CHILD_ENV: &str = "WATERFALL_UMBRIEL_HEADLESS_CHILD";

    fn wait_for<T>(mut check: impl FnMut() -> Option<T>, desc: &str, secs: f64) -> Result<T> {
        let deadline = Instant::now() + Duration::from_secs_f64(secs);
        while Instant::now() < deadline {
            if let Some(v) = check() {
                return Ok(v);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        anyhow::bail!("{desc}")
    }

    fn find_socket(dir: &Path, pred: impl Fn(&str) -> bool) -> Option<PathBuf> {
        fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            (pred(&name) && fs::metadata(&path).is_ok_and(|m| m.file_type().is_socket()))
                .then_some(path)
        })
    }

    fn cyan_count(img: &RgbImage, x0: u32, y0: u32, x1: u32, y1: u32) -> usize {
        let mut hits = 0;
        let x1 = x1.min(img.width());
        let y1 = y1.min(img.height());
        for y in y0..y1 {
            for x in x0..x1 {
                let [r, g, b] = img.get_pixel(x, y).0;
                if g.min(b).saturating_sub(r) > 110 {
                    hits += 1;
                }
            }
        }
        hits
    }

    fn ocr(img: &GrayImage, psm: &str) -> Result<String> {
        let w = img.width() + 20;
        let h = img.height() + 20;
        let mut padded = GrayImage::from_pixel(w, h, Luma([255]));
        imageops::overlay(&mut padded, img, 10, 10);
        let scaled = imageops::resize(&padded, w * 3, h * 3, imageops::FilterType::CatmullRom);
        let mut png = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageLuma8(scaled).write_to(&mut png, ImageFormat::Png)?;
        let mut child = Command::new("tesseract")
            .args(["stdin", "stdout", "--psm", psm])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("spawning tesseract")?;
        child
            .stdin
            .take()
            .context("tesseract stdin")?
            .write_all(&png.into_inner())?;
        let out = child.wait_with_output()?;
        anyhow::ensure!(out.status.success(), "tesseract failed");
        Ok(String::from_utf8(out.stdout)?
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "))
    }

    fn umbriel_json(args: &[&str]) -> Option<Value> {
        let out = Command::new("umbriel").args(args).output().ok()?;
        if !out.status.success() {
            return None;
        }
        serde_json::from_slice(&out.stdout).ok()
    }

    if env::var_os(CHILD_ENV).is_some() {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                // 1. Verify --probe detects Umbriel and wlr-layer-shell
                let probe = Command::new(env!("CARGO_BIN_EXE_waterfall"))
                    .arg("--probe")
                    .output()?;
                let probe_text = String::from_utf8_lossy(&probe.stdout);
                assert!(
                    probe_text.contains("Umbriel (Wayland)"),
                    "missing Umbriel display_mode:\n{probe_text}"
                );
                assert!(
                    probe_text.contains("UMBRIEL_SOCKET")
                        && probe_text.contains("set (matches WAYLAND_DISPLAY)"),
                    "missing UMBRIEL_SOCKET match:\n{probe_text}"
                );
                assert!(
                    probe_text.contains("wlr-layer-shell") && probe_text.contains("supported (v"),
                    "missing wlr-layer-shell:\n{probe_text}"
                );

                // 2. Open Backend with overlay enabled on HEADLESS-1
                let opts = Options::default();
                let mut backend = Backend::open(&opts).await?;
                assert_eq!(backend.screen.width, 1280);
                assert_eq!(backend.screen.height, 720);
                assert!(backend.screen.ink, "wlr-layer-shell overlay must be active");
                assert!(backend.renderer.is_some());
                // Allow Umbriel's initial layer-surface fade-in animation to complete,
                // and dismiss Umbriel's first-run keybinds overlay via virtual keyboard.
                backend
                    .execute(&json!({"type": "computer.press", "key": "escape"}))
                    .await?;
                tokio::time::sleep(Duration::from_millis(500)).await;

                // 3. Verify capture + overlay ink draw / hide / show / clear
                let box_cmd = json!({
                    "type": "computer.ink",
                    "tool": "pen",
                    "color": "cyan",
                    "size": 6,
                    "points": ["156,288", "464,288", "464,436", "156,436", "156,288"],
                });
                let label_cmd = json!({
                    "type": "computer.ink",
                    "tool": "text1",
                    "color": "cyan",
                    "size": 28,
                    "points": ["160,210"],
                    "text": "UMBRIEL OK",
                });
                backend.execute(&box_cmd).await?;
                backend.execute(&label_cmd).await?;
                let _ = Command::new("umbriel").arg("settle").status();
                tokio::time::sleep(Duration::from_millis(200)).await;
                let drawn = image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                assert_eq!(drawn.dimensions(), (1280, 720));
                let total_cyan = cyan_count(&drawn, 0, 0, 1280, 720);
                let top_cyan = cyan_count(&drawn, 150, 280, 470, 296);
                let sample = drawn.get_pixel(300, 288).0;
                if top_cyan <= 200 {
                    eprintln!("layers: {:?}", umbriel_json(&["layers", "--json"]));
                    eprintln!("umbriel.log:\n{}", fs::read_to_string("umbriel.log").unwrap_or_default());
                }
                assert!(
                    top_cyan > 200,
                    "top edge of cyan overlay box missing (top_cyan={top_cyan}, total_cyan={total_cyan}, sample@300,288={sample:?})"
                );
                assert!(
                    cyan_count(&drawn, 150, 428, 470, 444) > 200,
                    "bottom edge of cyan overlay box missing"
                );
                assert!(
                    cyan_count(&drawn, 150, 200, 420, 260) > 100,
                    "cyan overlay label missing"
                );

                backend
                    .renderer
                    .as_ref()
                    .context("missing renderer")?
                    .set_visible(false)
                    .await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                let hidden = image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                assert_eq!(
                    cyan_count(&hidden, 140, 190, 480, 460),
                    0,
                    "hidden overlay still visible"
                );

                backend
                    .renderer
                    .as_ref()
                    .context("missing renderer")?
                    .set_visible(true)
                    .await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                let restored = image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                assert!(
                    cyan_count(&restored, 150, 280, 470, 296) > 200,
                    "restored overlay box missing"
                );

                backend.execute(&json!({"type": "annotations.clear"})).await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                let cleared = image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                assert_eq!(
                    cyan_count(&cleared, 140, 190, 480, 460),
                    0,
                    "cleared overlay left cyan pixels"
                );

                // 4. Launch mousepad, test typing, drag-select replacement, Ctrl+Home, scroll
                let spawn_status = Command::new("umbriel")
                    .args(["msg", "spawn", "mousepad"])
                    .status()?;
                assert!(spawn_status.success(), "umbriel msg spawn mousepad failed");
                wait_for(
                    || {
                        let win = umbriel_json(&["focused-window", "--json"])?;
                        (win["app_id"].as_str() == Some("org.xfce.mousepad")).then_some(())
                    },
                    "mousepad never focused in Umbriel",
                    6.0,
                )?;
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = Command::new("umbriel")
                    .args(["msg", "window-toggle-maximize"])
                    .status();
                tokio::time::sleep(Duration::from_millis(250)).await;
                backend.execute(&json!({"type": "computer.inspect"})).await?;
                backend
                    .execute(&json!({"type": "computer.text", "text": "Waterfall is running"}))
                    .await?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                let typed = image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                let read_mousepad_top = |frame: &RgbImage| -> Result<String> {
                    let cropped = imageops::crop_imm(frame, 10, 42, 220, 26).to_image();
                    let bin = GrayImage::from_fn(cropped.width(), cropped.height(), |x, y| {
                        let b = cropped.get_pixel(x, y).0[2];
                        Luma([if b < 128 { 0 } else { 255 }])
                    });
                    ocr(&bin, "7")
                };
                let typed_text = read_mousepad_top(&typed)?;
                assert!(
                    typed_text.contains("is running"),
                    "expected typed text in mousepad, OCR saw {typed_text:?}"
                );

                // Drag-select across the typed line via virtual pointer and replace it
                backend
                    .execute(&json!({"type": "computer.move", "x": 14, "y": 54}))
                    .await?;
                backend
                    .execute(&json!({"type": "computer.drag", "button": "left"}))
                    .await?;
                for x in [60, 120, 180, 260] {
                    backend
                        .execute(&json!({"type": "computer.move", "x": x, "y": 54}))
                        .await?;
                }
                backend.execute(&json!({"type": "computer.release"})).await?;
                backend
                    .execute(&json!({"type": "computer.text", "text": "Waterfall is working"}))
                    .await?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                let replaced = image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                let replaced_text = read_mousepad_top(&replaced)?;
                assert!(
                    replaced_text.contains("is working"),
                    "expected replaced text in mousepad, OCR saw {replaced_text:?}"
                );

                // Test scrolling down and back up
                let doc: String = (1..55).map(|n| format!("\nDocument line {n:02}")).collect();
                backend
                    .execute(&json!({"type": "computer.text", "text": doc}))
                    .await?;
                backend
                    .execute(&json!({"type": "computer.hold", "key": "ctrl"}))
                    .await?;
                backend
                    .execute(&json!({"type": "computer.press", "key": "home"}))
                    .await?;
                backend.execute(&json!({"type": "computer.release"})).await?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                let at_top = read_mousepad_top(
                    &image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8(),
                )?;
                assert!(
                    at_top.contains("is working"),
                    "Ctrl+Home did not return to top, OCR saw {at_top:?}"
                );
                // Move cursor inside mousepad text area and scroll down then up
                backend
                    .execute(&json!({"type": "computer.move", "x": 400, "y": 360}))
                    .await?;
                backend
                    .execute(&json!({"type": "computer.scroll", "dy": -240, "dx": 0}))
                    .await?;
                tokio::time::sleep(Duration::from_millis(500)).await;
                let scrolled_down = read_mousepad_top(
                    &image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8(),
                )?;
                assert!(
                    !scrolled_down.contains("is working"),
                    "scroll down left editor at top, OCR saw {scrolled_down:?}"
                );
                backend
                    .execute(&json!({"type": "computer.scroll", "dy": 480, "dx": 0}))
                    .await?;
                tokio::time::sleep(Duration::from_millis(600)).await;
                let scrolled_up = read_mousepad_top(
                    &image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8(),
                )?;
                assert!(
                    scrolled_up.contains("is working"),
                    "scroll up did not return to top, OCR saw {scrolled_up:?}"
                );

                // 5. Switch workspace via hotkey space_right, launch galculator, click THROUGH cyan ink!
                backend
                    .execute(&json!({"type": "computer.hotkey", "name": "space_right"}))
                    .await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                let calc_spawn = Command::new("umbriel")
                    .args(["msg", "spawn", "galculator"])
                    .status()?;
                assert!(calc_spawn.success(), "umbriel msg spawn galculator failed");
                wait_for(
                    || {
                        let win = umbriel_json(&["focused-window", "--json"])?;
                        (win["app_id"].as_str() == Some("galculator")).then_some(())
                    },
                    "galculator never focused in Umbriel",
                    6.0,
                )?;
                tokio::time::sleep(Duration::from_millis(350)).await;
                // Make galculator fill the output so button coordinates are deterministic
                let _ = Command::new("umbriel")
                    .args(["msg", "window-toggle-maximize"])
                    .status();
                tokio::time::sleep(Duration::from_millis(250)).await;

                // Draw thick cyan ink over button '1' (x=130, y=550) and click right through it!
                backend
                    .execute(&json!({
                        "type": "computer.ink",
                        "tool": "pen",
                        "color": "cyan",
                        "size": 36,
                        "points": ["115,550", "145,550"],
                    }))
                    .await?;
                tokio::time::sleep(Duration::from_millis(200)).await;
                let inked_calc =
                    image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                assert!(
                    cyan_count(&inked_calc, 120, 540, 140, 560) > 100,
                    "cyan ink over galculator button 1 missing"
                );
                backend
                    .execute(&json!({"type": "computer.move", "x": 130, "y": 550}))
                    .await?;
                backend
                    .execute(&json!({"type": "computer.click", "button": "left"}))
                    .await?;
                for ch in "7*6".chars() {
                    backend
                        .execute(&json!({"type": "computer.press", "character": ch.to_string()}))
                        .await?;
                }
                backend
                    .execute(&json!({"type": "computer.press", "key": "enter"}))
                    .await?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                let calc_frame =
                    image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8();
                let calc_display = imageops::crop_imm(&calc_frame, 1100, 48, 165, 42).to_image();
                let calc_text = ocr(&DynamicImage::ImageRgb8(calc_display).to_luma8(), "7")?;
                assert!(
                    calc_text.contains("102"),
                    "expected click-through calculation 17*6=102, OCR saw {calc_text:?}"
                );
                backend.execute(&json!({"type": "annotations.clear"})).await?;

                // 6. Verify space_left returns to mousepad workspace and show_desktop runs cleanly
                backend
                    .execute(&json!({"type": "computer.hotkey", "name": "space_left"}))
                    .await?;
                wait_for(
                    || {
                        let win = umbriel_json(&["focused-window", "--json"])?;
                        (win["app_id"].as_str() == Some("org.xfce.mousepad")).then_some(())
                    },
                    "space_left did not return to mousepad workspace",
                    4.0,
                )?;
                backend
                    .execute(&json!({"type": "computer.hotkey", "name": "show_desktop"}))
                    .await?;

                // 7. If noctalia is available, verify spotlight opens Noctalia launcher idempotently
                if options::executable("noctalia").is_some() {
                    let mut noctalia = Command::new("noctalia")
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()
                        .context("spawning noctalia")?;
                    let _ = wait_for(
                        || {
                            Command::new("noctalia")
                                .args(["msg", "status"])
                                .stdout(Stdio::null())
                                .stderr(Stdio::null())
                                .status()
                                .ok()
                                .filter(|s| s.success())
                        },
                        "noctalia IPC never became ready",
                        8.0,
                    )?;
                    backend
                        .execute(&json!({"type": "computer.hotkey", "name": "spotlight"}))
                        .await?;
                    backend
                        .execute(&json!({"type": "computer.hotkey", "name": "spotlight"}))
                        .await?;
                    wait_for(
                        || {
                            let layers = umbriel_json(&["layers", "--json"])?;
                            layers
                                .as_array()?
                                .iter()
                                .any(|l| {
                                    l["namespace"].as_str() == Some("noctalia-panel")
                                        && l["focused"] == true
                                })
                                .then_some(())
                        },
                        "noctalia launcher panel never focused",
                        4.0,
                    )?;
                    let _ = Command::new("noctalia")
                        .args(["msg", "panel-close", "launcher"])
                        .status();
                    let _ = noctalia.kill();
                    let _ = noctalia.wait();
                }

                backend.reset().await?;
                drop(backend);

                // 8. Verify multi-monitor (all and VIRTUAL-2)
                let add_out = Command::new("umbriel")
                    .args(["output-create", "VIRTUAL-2", "1280x720"])
                    .status()?;
                assert!(add_out.success(), "umbriel output-create VIRTUAL-2 failed");
                wait_for(
                    || {
                        let outs = umbriel_json(&["outputs", "--json"])?;
                        (outs.as_array()?.len() == 2).then_some(())
                    },
                    "VIRTUAL-2 output never appeared",
                    4.0,
                )?;
                let all_opts =
                    {let mut options=Options::default();options.loaded_config.monitors=Some("all".parse()?);options};
                let mut multi = Backend::open(&all_opts).await?;
                assert_eq!(multi.screen.width, 2560);
                assert_eq!(multi.screen.height, 720);
                assert!(multi.screen.ink, "multi-output overlay must be active");
                tokio::time::sleep(Duration::from_millis(500)).await;
                multi
                    .execute(&json!({
                        "type": "computer.ink",
                        "tool": "pen",
                        "color": "cyan",
                        "size": 12,
                        "points": ["200,200", "320,200"],
                    }))
                    .await?;
                multi
                    .execute(&json!({
                        "type": "computer.ink",
                        "tool": "pen",
                        "color": "cyan",
                        "size": 12,
                        "points": ["1500,200", "1620,200"],
                    }))
                    .await?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                let multi_frame =
                    image::load_from_memory(&multi.capture.jpeg().await?)?.to_rgb8();
                assert_eq!(multi_frame.dimensions(), (2560, 720));
                assert!(
                    cyan_count(&multi_frame, 190, 185, 330, 215) > 200,
                    "cyan ink missing on first output"
                );
                assert!(
                    cyan_count(&multi_frame, 1490, 185, 1630, 215) > 200,
                    "cyan ink missing on second output (VIRTUAL-2)"
                );
                multi.reset().await?;
                drop(multi);

                let second_opts =
                    {let mut options=Options::default();options.loaded_config.monitors=Some("VIRTUAL-2".parse()?);options};
                let mut second = Backend::open(&second_opts).await?;
                assert_eq!(second.screen.width, 1280);
                assert_eq!(second.screen.height, 720);
                assert!(second.screen.ink);
                second.reset().await?;
                Ok(())
            });
    }

    let dir = tempfile::tempdir()?;
    let path_env = env::var("PATH").unwrap_or_default();
    let ld_env = env::var("LD_LIBRARY_PATH").unwrap_or_default();
    let dbus_addr = env::var("DBUS_SESSION_BUS_ADDRESS").ok();
    let log = fs::File::create(dir.path().join("umbriel.log"))?;
    let log_err = log.try_clone()?;

    let mut umbriel_cmd = Command::new("umbriel");
    umbriel_cmd
        .env_clear()
        .env("PATH", &path_env)
        .env("HOME", dir.path())
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("XDG_STATE_HOME", dir.path())
        .env("XDG_CACHE_HOME", dir.path())
        .env("XDG_DATA_HOME", dir.path())
        .env("WLR_BACKENDS", "headless")
        .env("WLR_LIBINPUT_NO_DEVICES", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    if !ld_env.is_empty() {
        umbriel_cmd.env("LD_LIBRARY_PATH", &ld_env);
    }
    if let Some(addr) = &dbus_addr {
        umbriel_cmd.env("DBUS_SESSION_BUS_ADDRESS", addr);
    }
    let mut server = umbriel_cmd.spawn().context("spawning headless umbriel")?;

    let result = (|| -> Result<()> {
        let wayland = wait_for(
            || find_socket(dir.path(), |n| n.starts_with("wayland-")),
            "headless umbriel created no Wayland socket",
            5.0,
        )?;
        let ipc = wait_for(
            || {
                find_socket(dir.path(), |n| {
                    n.starts_with("umbriel-") && n.ends_with(".sock")
                })
            },
            "headless umbriel created no IPC socket",
            5.0,
        )?;
        let wd = wayland
            .file_name()
            .context("wayland display name")?
            .to_string_lossy()
            .into_owned();

        let mut child = Command::new(env::current_exe()?);
        child
            .args([
                "--exact",
                "umbriel_headless_overlay_input_multimonitor_and_noctalia",
                "--ignored",
                "--nocapture",
            ])
            .current_dir(dir.path())
            .env_clear()
            .env(CHILD_ENV, "1")
            .env("PATH", &path_env)
            .env("HOME", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .env("XDG_STATE_HOME", dir.path())
            .env("XDG_CACHE_HOME", dir.path())
            .env("XDG_DATA_HOME", dir.path())
            .env("XDG_SESSION_TYPE", "wayland")
            .env("XDG_CURRENT_DESKTOP", "umbriel")
            .env("WAYLAND_DISPLAY", &wd)
            .env("UMBRIEL_SOCKET", &ipc)
            .env("YDOTOOL_SOCKET", dir.path().join("blocked"));
        if !ld_env.is_empty() {
            child.env("LD_LIBRARY_PATH", &ld_env);
        }
        if let Some(addr) = &dbus_addr {
            child.env("DBUS_SESSION_BUS_ADDRESS", addr);
        }
        let status = child.status()?;
        anyhow::ensure!(status.success(), "headless umbriel child test failed");
        Ok(())
    })();

    let _ = server.kill();
    let _ = server.wait();
    result
}
