use std::io::{self, IsTerminal, Write};

use std::time::Instant;

use video_rust_encoder::{Event, Options, Outcome, Rate, event_log};

pub use video_rust_encoder::SEPARATOR;

pub struct Terminal<'a> {
    options: &'a Options,
    bitrate: &'a str,
    interactive: bool,
    progress_width: usize,
    started: Instant,
    position: f64,
}

impl<'a> Terminal<'a> {
    pub fn new(options: &'a Options, bitrate: &'a str) -> Self {
        match options.rate {
            Rate::Crf(crf) => println!(
                "✓ 使用 CRF 模式，CRF 值：{crf}，最大处理轮数：{}",
                options.rounds
            ),
            Rate::Bitrate(_) => println!("✓ 使用固定码率模式，目标码率：{bitrate}"),
        }
        Self {
            options,
            bitrate,
            interactive: io::stdout().is_terminal() && io::stderr().is_terminal(),
            progress_width: 0,
            started: Instant::now(),
            position: 0.0,
        }
    }

    pub fn end_progress(&mut self) {
        if self.progress_width > 0 {
            eprintln!();
            self.progress_width = 0;
        }
    }

    fn round_label(&self, round: usize) -> String {
        if matches!(self.options.rate, Rate::Crf(_)) && self.options.rounds > 1 {
            format!("第{round}/{}轮进度", self.options.rounds)
        } else {
            "处理进度".into()
        }
    }

    fn progress_line(&self, round: usize, duration: Option<f64>, finished: bool) -> String {
        let elapsed = self.started.elapsed().as_secs_f64();
        let speed = self.position / elapsed.max(0.001);
        let label = self.round_label(round);
        let elapsed = clock(elapsed);
        if let Some(duration) = duration {
            let position = if finished {
                duration
            } else {
                self.position.min(duration)
            };
            let percent = (position / duration * 100.0).floor() as usize;
            let filled = percent * 24 / 100;
            let bar = format!("{}{}", "█".repeat(filled), "░".repeat(24 - filled));
            let remaining = if finished {
                clock(0.0)
            } else if speed > 0.0 {
                clock((duration - position) / speed)
            } else {
                "--:--".into()
            };
            format!(
                "  {label}：{percent:>3}%|{bar}| {position:.1}/{duration:.1}s [{elapsed}<{remaining}, {speed:.2}s/s]"
            )
        } else {
            format!(
                "  {label}：{:.1}s [{elapsed}, {speed:.2}s/s]",
                self.position
            )
        }
    }

    pub fn event(&mut self, event: Event) {
        match event {
            Event::Progress {
                round,
                seconds,
                duration,
                ..
            } => {
                self.position = seconds;
                if self.interactive {
                    let line = self.progress_line(round, duration, false);
                    let width = line.chars().count();
                    let padding = self.progress_width.saturating_sub(width);
                    eprint!("\r{line}{:padding$}", "");
                    let _ = io::stderr().flush();
                    self.progress_width = width;
                }
            }
            Event::RoundDone {
                round, duration, ..
            } => {
                let line = self.progress_line(round, duration, true);
                if self.progress_width > 0 {
                    let padding = self.progress_width.saturating_sub(line.chars().count());
                    eprintln!("\r{line}{:padding$}", "");
                    self.progress_width = 0;
                } else {
                    println!("{line}");
                }
                self.log(&event);
            }
            event => {
                self.end_progress();
                if matches!(event, Event::Encoding { .. }) {
                    self.started = Instant::now();
                    self.position = 0.0;
                }
                self.log(&event);
            }
        }
    }

    fn log(&self, event: &Event) {
        let message = event_log(event, self.options, Some(self.bitrate));
        if message.is_empty() {
            return;
        }
        if matches!(
            event,
            Event::Warning(_)
                | Event::AttemptRestarted { .. }
                | Event::Finished {
                    outcome: Outcome::Failed,
                    ..
                }
        ) {
            eprintln!("{message}");
        } else {
            println!("{message}");
        }
    }
}
fn clock(seconds: f64) -> String {
    let seconds = seconds.round() as u64;
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}
