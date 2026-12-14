// SPDX-License-Identifier: GPL-3.0-only
//! Plays a quiet 440 Hz sine for about two seconds, exercising latency
//! queries, pause, flush and drain along the way.

use std::time::{Duration, Instant};

fn main() -> std::io::Result<()> {
    const RATE: u32 = 48000;
    const CHANNELS: u8 = 2;
    const AMPLITUDE: f32 = 0.1;

    let t0 = Instant::now();
    let mut p = fpulse::Playback::open("fpulse example", "440 Hz sine", RATE, CHANNELS)?;
    println!(
        "opened in {:?}: {} Hz, {} channels",
        t0.elapsed(),
        p.rate(),
        p.channels()
    );

    let mut phase = 0.0f32;
    let step = 440.0 * std::f32::consts::TAU / RATE as f32;
    let mut chunk = |frames: usize| -> Vec<f32> {
        let mut v = Vec::with_capacity(frames * CHANNELS as usize);
        for _ in 0..frames {
            let s = phase.sin() * AMPLITUDE;
            phase = (phase + step) % std::f32::consts::TAU;
            v.extend(std::iter::repeat_n(s, CHANNELS as usize));
        }
        v
    };
    let ms = |frames: u64| frames as f64 * 1000.0 / RATE as f64;

    // First second: 20 ms chunks, reporting the latency now and then.
    for i in 0..50 {
        p.write(&chunk(960))?;
        if i % 10 == 9 {
            let l = p.latency_frames()?;
            println!("{:6.0?} latency {l} frames ({:.1} ms)", t0.elapsed(), ms(l));
        }
    }

    // Pause: the server stops asking for data once its buffer is full.
    let t = Instant::now();
    p.set_paused(true)?;
    println!("pause took {:?}", t.elapsed());
    let l1 = p.latency_frames()?;
    let pending = chunk(RATE as usize / 2);
    let t = Instant::now();
    let took = p.write_timeout(&pending, Duration::from_millis(100))?;
    println!(
        "paused: latency {l1} frames; write_timeout accepted {} of {} samples in {:?}",
        took,
        pending.len(),
        t.elapsed()
    );
    std::thread::sleep(Duration::from_millis(300));
    let l2 = p.latency_frames()?;
    println!(
        "after 300 ms paused, latency {l2} frames ({:.1} ms)",
        ms(l2)
    );

    // Seek-like: drop what is buffered, resume, and play another second.
    let t = Instant::now();
    p.flush()?;
    println!(
        "flush took {:?}, latency now {} frames",
        t.elapsed(),
        p.latency_frames()?
    );
    p.set_paused(false)?;
    for _ in 0..50 {
        p.write(&chunk(960))?;
    }
    let l = p.latency_frames()?;
    println!("before drain latency {l} frames ({:.1} ms)", ms(l));
    let t = Instant::now();
    p.drain()?;
    println!(
        "drain took {:?}, latency after {} frames",
        t.elapsed(),
        p.latency_frames()?
    );
    let t = Instant::now();
    drop(p);
    println!("close took {:?}; total {:?}", t.elapsed(), t0.elapsed());
    Ok(())
}
