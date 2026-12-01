//! Performance baseline: decode wall-clock + peak RSS and encode
//! wall-clock at default settings for a set of files.
//!
//! ```text
//! heifbench [--runs N] [--threads N|auto] [--no-encode] [--framework] file.heic [file.avif ...]
//! ```
//!
//! * decode: `HeifFile::parse` + `decode_primary` (direct factories,
//!   under an `ExecutionContext` of `--threads` workers — default 1,
//!   the serial contract), median of N runs (default 3) in this
//!   process, plus the peak
//!   resident set size of a child process that decodes the file once
//!   (`/usr/bin/time -l` on macOS, `-v` on Linux; `n/a` without it).
//! * encode: the decoded picture re-encoded with `EncodeOptions`
//!   defaults for HEVC (`intra` at QP 18, filters, the automatic grid) and for AV1 (quality 60,
//!   `fast`) under the same thread budget, median of N runs; the AV1 run is skipped for pictures
//!   above 4 MP unless `--all-encodes` is given (it is slow).
//!
//! * hash: FNV-1a 64 over the decoded output planes (the byte-identity
//!   gate for the optimisation rounds: the value must not move).
//!
//! Prints a Markdown table; the README's "Performance baseline"
//! section carries the last run on the reference machine.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use oxideav_heif::HeifFile;
use oxideav_heif::decode::{ItemDecoder, decode_primary};
use oxideav_heif::encode::{EncodeOptions, StillCodec, encode_still};

fn fnv1a64(planes: &[oxideav_heif::Plane]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for p in planes {
        for b in &p.data {
            h ^= *b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

fn fnv1a64_from(mut h: u64, bytes: &[u8]) -> u64 {
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn fnv1a64_bytes(bytes: &[u8]) -> u64 {
    fnv1a64_from(FNV_OFFSET, bytes)
}

/// One running FNV-1a per plane, so a picture fed band by band and a
/// picture fed whole give the same value.
#[derive(Default)]
struct PlaneDigests(Vec<u64>);

impl PlaneDigests {
    fn feed(&mut self, plane: usize, bytes: &[u8]) {
        if self.0.len() <= plane {
            self.0.resize(plane + 1, FNV_OFFSET);
        }
        self.0[plane] = fnv1a64_from(self.0[plane], bytes);
    }
    fn value(&self) -> u64 {
        self.0
            .iter()
            .fold(FNV_OFFSET, |h, d| fnv1a64_from(h, &d.to_le_bytes()))
    }
}

/// The registry path: the `"heif"` demuxer's first still packet
/// through the registry's `"heif"` decoder under `threads` workers.
/// Returns the frame and the stream parameters describing it.
fn framework_decode(
    ctx: &oxideav_core::RuntimeContext,
    bytes: &[u8],
    threads: usize,
) -> (oxideav_core::VideoFrame, oxideav_core::CodecParameters) {
    use oxideav_core::Frame;
    let mut demuxer = ctx
        .containers
        .open_demuxer(
            "heif",
            Box::new(std::io::Cursor::new(bytes.to_vec())),
            &ctx.codecs,
        )
        .expect("demuxer");
    let params = demuxer.streams()[0].params.clone();
    let pkt = demuxer.next_packet().expect("packet");
    drop(demuxer);
    let mut dec = ctx.codecs.first_decoder(&params).expect("decoder");
    dec.set_execution_context(&oxideav_core::ExecutionContext::with_threads(threads));
    dec.send_packet(&pkt).expect("send_packet");
    drop(pkt);
    loop {
        match dec.receive_frame().expect("frame") {
            Frame::Video(v) => return (v, params),
            _ => continue,
        }
    }
}

fn framework_context() -> oxideav_core::RuntimeContext {
    let mut ctx = oxideav_core::RuntimeContext::new();
    oxideav_h265::register(&mut ctx);
    oxideav_av1::register(&mut ctx);
    oxideav_h264::register(&mut ctx);
    oxideav_heif::register(&mut ctx);
    ctx
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!(
            "usage: heifbench [--runs N] [--threads N|auto] [--no-encode] [--all-encodes] \
             [--grid none|<tile>] [--write <out.avif|out.heic>] <file>..."
        );
        std::process::exit(2);
    }
    // Child mode: decode once (peak RSS measured by the parent).
    if args[0] == "--child-framework" {
        let bytes = std::fs::read(&args[1]).expect("read");
        let threads: usize = args.get(2).and_then(|t| t.parse().ok()).unwrap_or(1);
        let ctx = framework_context();
        let (frame, _) = framework_decode(&ctx, &bytes, threads);
        println!("{} planes", frame.planes.len());
        return;
    }
    if args[0] == "--child" {
        let bytes = std::fs::read(&args[1]).expect("read");
        let threads: usize = args.get(2).and_then(|t| t.parse().ok()).unwrap_or(1);
        let f = HeifFile::parse(&bytes).expect("parse");
        let dec = ItemDecoder::direct()
            .with_execution_context(&oxideav_core::ExecutionContext::with_threads(threads));
        let img = decode_primary(&f, dec).expect("decode");
        println!("{}x{}", img.width(), img.height());
        return;
    }
    // `--child-rgba <file> [threads]`: the contract's packed RGBA of
    // the primary, once (peak RSS measured by the parent).
    if args[0] == "--child-rgba" {
        let bytes = std::fs::read(&args[1]).expect("read");
        let threads: usize = args.get(2).and_then(|t| t.parse().ok()).unwrap_or(1);
        let opts = oxideav_heif::api::DecodeOptions::default().with_threads(Some(threads));
        let rgba = oxideav_heif::decode_with(&bytes, &opts)
            .expect("decode")
            .to_rgba8_with_threads(threads);
        println!("{} bytes", rgba.len());
        return;
    }
    // `--child-bands <file> [threads] [planes|rgba]`: the primary
    // decoded band by band, each band reduced to a digest (after its
    // conversion to packed RGBA for `rgba`) and dropped — the
    // bounded-memory path (peak RSS measured by the parent).
    if args[0] == "--child-bands" {
        let bytes = std::fs::read(&args[1]).expect("read");
        let threads: usize = args.get(2).and_then(|t| t.parse().ok()).unwrap_or(1);
        let rgba = args.get(3).is_some_and(|m| m == "rgba");
        let opts = oxideav_heif::api::DecodeOptions::default().with_threads(Some(threads));
        let mut digest = PlaneDigests::default();
        let how = oxideav_heif::decode_bands_with(&bytes, &opts, |_, band| {
            if rgba {
                digest.feed(0, &band.to_rgba8_with_threads(threads));
            } else {
                for (p, plane) in band.planes.iter().enumerate() {
                    digest.feed(p, &plane.data);
                }
            }
            Ok(())
        })
        .expect("decode");
        println!("{} bands {:016x}", how.bands, digest.value());
        return;
    }
    // `--bands [--runs N] [--threads N] <file>...`: the whole-picture
    // decode against the band-by-band one — time, peak RSS of a fresh
    // process for each (planes only, and with the conversion to packed
    // RGBA), and the digests, which must agree.
    if args[0] == "--bands" {
        let mut runs = 5usize;
        let mut threads = 1usize;
        let mut files = Vec::new();
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--runs" => {
                    runs = args[i + 1].parse().expect("--runs N");
                    i += 1;
                }
                "--threads" => {
                    threads = args[i + 1].parse().expect("--threads N");
                    i += 1;
                }
                a => files.push(PathBuf::from(a)),
            }
            i += 1;
        }
        println!(
            "| File | Picture | Bands | Whole decode | Band decode (median of {runs}, {threads} worker(s)) | Peak RSS whole | Peak RSS bands | Peak RSS whole + RGBA | Peak RSS bands + RGBA |"
        );
        println!("|---|---|---|---|---|---|---|---|---|");
        for path in files {
            let bytes = std::fs::read(&path).expect("read");
            let opts = oxideav_heif::api::DecodeOptions::default().with_threads(Some(threads));
            let (mut whole, mut banded) = (Vec::new(), Vec::new());
            let mut shape = String::new();
            for _ in 0..runs {
                let t0 = Instant::now();
                let img = oxideav_heif::decode_with(&bytes, &opts).expect("decode");
                let t1 = Instant::now();
                let mut want = PlaneDigests::default();
                for (p, plane) in img.planes.iter().enumerate() {
                    want.feed(p, &plane.data);
                }
                let want_rgba = fnv1a64_bytes(&img.to_rgba8_with_threads(threads));
                let dims = (img.width(), img.height());
                drop(img);
                let mut got = PlaneDigests::default();
                let mut got_rgba = FNV_OFFSET;
                let t2 = Instant::now();
                let mut spent_outside = Duration::ZERO;
                let how = oxideav_heif::decode_bands_with(&bytes, &opts, |_, band| {
                    let t = Instant::now();
                    for (p, plane) in band.planes.iter().enumerate() {
                        got.feed(p, &plane.data);
                    }
                    got_rgba = fnv1a64_from(got_rgba, &band.to_rgba8_with_threads(threads));
                    spent_outside += t.elapsed();
                    Ok(())
                })
                .expect("band decode");
                let t3 = Instant::now();
                assert_eq!(got.value(), want.value(), "the bands are not the picture");
                assert_eq!(got_rgba, want_rgba, "the bands' RGBA is not the picture's");
                assert_eq!((how.width, how.height), dims);
                whole.push(t1 - t0);
                banded.push((t3 - t2).saturating_sub(spent_outside));
                shape = format!(
                    "{}×{} | {} of {} rows",
                    how.width, how.height, how.bands, how.band_rows
                );
            }
            let rss = |mode: &[&str]| -> String {
                Command::new("/usr/bin/time")
                    .arg(if cfg!(target_os = "macos") {
                        "-l"
                    } else {
                        "-v"
                    })
                    .arg(std::env::current_exe().expect("exe"))
                    .arg(mode[0])
                    .arg(&path)
                    .arg(threads.to_string())
                    .args(&mode[1..])
                    .output()
                    .ok()
                    .and_then(|o| {
                        String::from_utf8_lossy(&o.stderr)
                            .lines()
                            .find(|l| l.to_ascii_lowercase().contains("maximum resident set size"))
                            .and_then(|l| l.split_whitespace().find_map(|w| w.parse::<u64>().ok()))
                    })
                    .map(|v| {
                        let b = if cfg!(target_os = "macos") {
                            v
                        } else {
                            v * 1024
                        };
                        format!("{:.0} MiB", b as f64 / 1048576.0)
                    })
                    .unwrap_or_else(|| "n/a".into())
            };
            let ms = |v: Vec<Duration>| median(v).as_secs_f64() * 1e3;
            println!(
                "| {} | {shape} | {:.0} ms | {:.0} ms | {} | {} | {} | {} |",
                path.file_name().unwrap().to_string_lossy(),
                ms(whole),
                ms(banded),
                rss(&["--child"]),
                rss(&["--child-bands", "planes"]),
                rss(&["--child-rgba"]),
                rss(&["--child-bands", "rgba"]),
            );
        }
        return;
    }
    // `--rgba [--runs N] [--threads N] <file>...`: a viewer's path —
    // open (parse + `info`), decode the primary, convert to packed
    // RGBA — each phase timed (median of N), the peak RSS of a fresh
    // process doing all three, and a digest of the RGBA bytes.
    if args[0] == "--rgba" {
        let mut runs = 5usize;
        let mut threads = 1usize;
        let mut files = Vec::new();
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--runs" => {
                    runs = args[i + 1].parse().expect("--runs N");
                    i += 1;
                }
                "--threads" => {
                    threads = args[i + 1].parse().expect("--threads N");
                    i += 1;
                }
                a => files.push(PathBuf::from(a)),
            }
            i += 1;
        }
        println!(
            "| File | Picture | Open | Decode | RGBA | RGBA, per-sample kernel | Total (median of {runs}, {threads} worker(s)) | Peak RSS | RGBA FNV-1a |"
        );
        println!("|---|---|---|---|---|---|---|---|---|");
        for path in files {
            let bytes = std::fs::read(&path).expect("read");
            let opts = oxideav_heif::api::DecodeOptions::default().with_threads(Some(threads));
            let (mut open, mut decode, mut rgba, mut total, mut kernel) =
                (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
            let mut digest = 0u64;
            let mut shape = String::new();
            for _ in 0..runs {
                let t0 = Instant::now();
                let f = HeifFile::parse(&bytes).expect("parse");
                let info = oxideav_heif::api::info_of(&f).expect("info");
                let t1 = Instant::now();
                let img = oxideav_heif::decode_file(&f, &opts).expect("decode");
                let t2 = Instant::now();
                let out = img.to_rgba8_with_threads(threads);
                let t3 = Instant::now();
                // The conversion `to_rgba8` replaced, run in the same
                // process under the same load: one call of the
                // per-sample kernel per pixel, 8-bit quantisation.
                if let Ok(frame) = img.to_frame() {
                    let colr = img.color.to_colr();
                    let top = frame.format.max_value() as f64;
                    let has_alpha = frame.format.has_alpha;
                    let mut reference =
                        Vec::with_capacity(frame.width as usize * frame.height as usize * 4);
                    let t = Instant::now();
                    oxideav_heif::rgb::for_each_pixel(
                        frame.width,
                        frame.height,
                        frame.format,
                        &frame.planes,
                        Some(&colr),
                        |rgb, a| {
                            reference
                                .extend(rgb.map(|v| (v * 255.0).round().clamp(0.0, 255.0) as u8));
                            reference.push(if has_alpha {
                                (a as f64 / top * 255.0).round().clamp(0.0, 255.0) as u8
                            } else {
                                255
                            });
                        },
                    )
                    .expect("kernel");
                    kernel.push(t.elapsed());
                    assert!(reference == out, "the two conversions differ");
                }
                open.push(t1 - t0);
                decode.push(t2 - t1);
                rgba.push(t3 - t2);
                total.push(t3 - t0);
                digest = fnv1a64(&[oxideav_heif::Plane::new(out.len(), out)]);
                shape = format!("{}×{} {:?}", info.width, info.height, info.format);
            }
            let rss = Command::new("/usr/bin/time")
                .arg(if cfg!(target_os = "macos") {
                    "-l"
                } else {
                    "-v"
                })
                .arg(std::env::current_exe().expect("exe"))
                .arg("--child-rgba")
                .arg(&path)
                .arg(threads.to_string())
                .output()
                .ok()
                .and_then(|o| {
                    String::from_utf8_lossy(&o.stderr)
                        .lines()
                        .find(|l| l.to_ascii_lowercase().contains("maximum resident set size"))
                        .and_then(|l| l.split_whitespace().find_map(|w| w.parse::<u64>().ok()))
                })
                .map(|v| {
                    let b = if cfg!(target_os = "macos") {
                        v
                    } else {
                        v * 1024
                    };
                    format!("{:.0} MiB", b as f64 / 1048576.0)
                })
                .unwrap_or_else(|| "n/a".into());
            let ms = |v: Vec<Duration>| median(v).as_secs_f64() * 1e3;
            println!(
                "| {} | {shape} | {:.2} ms | {:.0} ms | {:.0} ms | {:.0} ms | {:.0} ms | {rss} | {digest:016x} |",
                path.file_name().unwrap().to_string_lossy(),
                ms(open),
                ms(decode),
                ms(rgba),
                ms(kernel),
                ms(total),
            );
        }
        return;
    }
    let mut runs = 3usize;
    let mut threads = 1usize;
    let mut encode = true;
    let mut all_encodes = false;
    // `--framework`: time (and measure the peak RSS of) the registry
    // path — demuxer packet → registry `"heif"` decoder — next to the
    // direct one; its output digest must equal the direct decode's.
    let mut framework = false;
    // `--grid none` codes one item whatever the size (the automatic
    // 512-px grid above 4 MP otherwise); `--grid <tile>` an explicit grid.
    let mut grid: Option<u32> = None;
    // `--write <path>`: the first file's decoded primary re-encoded —
    // AV1 (quality 60) for an `.avif` path, HEVC (the defaults) for any
    // other — and written out: the 12 MP decode-budget sources.
    let mut write: Option<PathBuf> = None;
    let mut files: Vec<PathBuf> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--runs" => {
                runs = args[i + 1].parse().expect("--runs N");
                i += 1;
            }
            "--threads" => {
                threads = match args[i + 1].as_str() {
                    "auto" => oxideav_core::ExecutionContext::auto().threads,
                    n => n.parse().expect("--threads N|auto"),
                };
                i += 1;
            }
            "--no-encode" => encode = false,
            "--framework" => framework = true,
            "--all-encodes" => all_encodes = true,
            "--grid" => {
                grid = Some(match args[i + 1].as_str() {
                    "none" => 0,
                    n => n.parse().expect("--grid none|<tile>"),
                });
                i += 1;
            }
            "--write" => {
                write = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            a => files.push(PathBuf::from(a)),
        }
        i += 1;
    }
    println!("threads: {threads}");
    println!(
        "| File | Size | Layout | Items | Decode (median of {runs}) | Peak RSS (decode) | Encode HEVC default | Encode AV1 default | Output FNV-1a |"
    );
    println!("|---|---|---|---|---|---|---|---|---|");
    for path in files {
        let bytes = std::fs::read(&path).expect("read");
        let mut times = Vec::with_capacity(runs);
        let mut img = None;
        let mut items = 0;
        for _ in 0..runs {
            let t = Instant::now();
            let f = HeifFile::parse(&bytes).expect("parse");
            let dec = ItemDecoder::direct()
                .with_execution_context(&oxideav_core::ExecutionContext::with_threads(threads));
            let d = decode_primary(&f, dec).expect("decode");
            times.push(t.elapsed());
            items = f.meta().map(|m| m.items.len()).unwrap_or(0);
            img = Some(d);
        }
        let img = img.unwrap();
        let decode = median(times);
        let child_rss = |mode: &str| -> String {
            let flag = if cfg!(target_os = "macos") {
                "-l"
            } else {
                "-v"
            };
            let exe = std::env::current_exe().expect("exe");
            match Command::new("/usr/bin/time")
                .arg(flag)
                .arg(&exe)
                .arg(mode)
                .arg(&path)
                .arg(threads.to_string())
                .output()
            {
                Ok(o) => {
                    let text = String::from_utf8_lossy(&o.stderr);
                    text.lines()
                        .find(|l| l.to_ascii_lowercase().contains("maximum resident set size"))
                        .and_then(|l| {
                            l.split_whitespace()
                                .filter_map(|w| w.parse::<u64>().ok())
                                .next()
                        })
                        .map(|v| {
                            // macOS reports bytes, GNU time kilobytes.
                            let bytes = if cfg!(target_os = "macos") {
                                v
                            } else {
                                v * 1024
                            };
                            format!("{:.0} MiB", bytes as f64 / 1048576.0)
                        })
                        .unwrap_or_else(|| "n/a".into())
                }
                Err(_) => "n/a".into(),
            }
        };
        if framework {
            let ctx = framework_context();
            let mut times = Vec::with_capacity(runs);
            let mut hash = 0;
            for _ in 0..runs {
                let t = Instant::now();
                let (frame, params) = framework_decode(&ctx, &bytes, threads);
                times.push(t.elapsed());
                // The digest is over the visible samples, as the direct
                // path's (outside the timed span).
                let f = oxideav_heif::HeifFrame::from_core(
                    &frame,
                    params.width.expect("width"),
                    params.height.expect("height"),
                    params.pixel_format.expect("pixel format"),
                )
                .expect("frame");
                hash = fnv1a64(&f.tight().planes);
            }
            eprintln!(
                "framework path: {} decode {:.3} s, peak RSS {}, output FNV-1a {hash:016x}",
                path.file_name().unwrap().to_string_lossy(),
                median(times).as_secs_f64(),
                child_rss("--child-framework"),
            );
        }
        let layout = format!(
            "{}×{} {:?} {}-bit{}",
            img.width(),
            img.height(),
            img.frame.format.chroma,
            img.frame.format.bit_depth,
            if img.frame.format.has_alpha {
                " +α"
            } else {
                ""
            }
        );
        // Peak RSS of a fresh process decoding once.
        let rss = child_rss("--child");
        let mut enc_hevc = "—".to_string();
        let mut enc_av1 = "—".to_string();
        if let Some(out) = write.take() {
            let avif = out
                .extension()
                .map(|e| e.eq_ignore_ascii_case("avif"))
                .unwrap_or(false);
            let mut opts = EncodeOptions::default()
                .with_grid_tile(grid)
                .with_threads(Some(threads));
            if avif {
                opts = opts.with_codec(StillCodec::Av1).with_av1_quality(Some(60));
            }
            let s = Instant::now();
            let bytes = encode_still(&img.frame, &opts).expect("encode");
            eprintln!(
                "wrote {} ({} bytes, {:.2} s)",
                out.display(),
                bytes.len(),
                s.elapsed().as_secs_f64()
            );
            std::fs::write(&out, bytes).expect("write");
        }
        if encode {
            let mut t = Vec::new();
            for _ in 0..runs {
                let s = Instant::now();
                let opts = EncodeOptions::default()
                    .with_grid_tile(grid)
                    .with_threads(Some(threads));
                let out = encode_still(&img.frame, &opts).expect("hevc encode");
                t.push(s.elapsed());
                if t.len() == 1 {
                    enc_hevc = format!("{:.2} s ({} KiB)", 0.0, out.len() / 1024);
                }
            }
            let m = median(t);
            enc_hevc = format!(
                "{:.2} s{}",
                m.as_secs_f64(),
                &enc_hevc[enc_hevc.find(" (").unwrap_or(enc_hevc.len())..]
            );
            let big = img.width() as u64 * img.height() as u64 > 4_000_000;
            if !big || all_encodes {
                let mut t = Vec::new();
                let opts = EncodeOptions::default()
                    .with_codec(StillCodec::Av1)
                    .with_av1_quality(Some(60))
                    .with_grid_tile(grid)
                    .with_threads(Some(threads));
                let mut size = 0;
                for _ in 0..runs {
                    let s = Instant::now();
                    let out = encode_still(&img.frame, &opts).expect("av1 encode");
                    t.push(s.elapsed());
                    size = out.len();
                }
                enc_av1 = format!("{:.2} s ({} KiB)", median(t).as_secs_f64(), size / 1024);
            } else {
                enc_av1 = "skipped (>4 MP; --all-encodes)".into();
            }
        }
        println!(
            "| {} | {} KiB | {} | {} | {:.3} s | {} | {} | {} | {:016x} |",
            path.file_name().unwrap().to_string_lossy(),
            bytes.len() / 1024,
            layout,
            items,
            decode.as_secs_f64(),
            rss,
            enc_hevc,
            enc_av1,
            fnv1a64(&img.frame.tight().planes)
        );
    }
}
