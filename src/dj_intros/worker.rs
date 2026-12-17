//! sherpa-onnx can exit the process or throw a C++ exception when loading a bad model.
//! Keep one persistent worker so neither failure can stop sync or reload the model per song.
use std::{
    ffi::OsStr,
    io::{self, Read, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use anyhow::{Context, ensure};

use super::{FETCH_LIMIT, Timing, audio::Separator};

pub(crate) const WORKER_ARG: &str = "--dj-intro-worker";

pub(super) struct Worker {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
}

impl Worker {
    pub(super) fn start(vocals: &Path, accompaniment: &Path) -> anyhow::Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .arg(WORKER_ARG)
            .arg(vocals)
            .arg(accompaniment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let input = child.stdin.take().expect("piped child stdin");
        let output = child.stdout.take().expect("piped child stdout");
        let mut worker = Self {
            child,
            input,
            output,
        };
        let mut ready = [0];
        worker.output.read_exact(&mut ready)?;
        ensure!(ready == [1], "Spleeter startup failed");
        Ok(worker)
    }

    pub(super) fn analyze(&mut self, bytes: &[u8]) -> io::Result<Timing> {
        self.input.write_all(&(bytes.len() as u32).to_le_bytes())?;
        self.input.write_all(bytes)?;
        let onset = read_i32(&mut self.output)?;
        let duration = read_i32(&mut self.output)?;
        Ok((onset >= 0).then_some((onset, duration)))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_i32(input: &mut impl Read) -> io::Result<i32> {
    let mut bytes = [0; 4];
    input.read_exact(&mut bytes)?;
    Ok(i32::from_le_bytes(bytes))
}

pub(crate) fn run_worker(
    vocals: Option<&OsStr>,
    accompaniment: Option<&OsStr>,
) -> anyhow::Result<()> {
    let engine = Separator::load(
        Path::new(vocals.context("missing vocals model")?),
        Path::new(accompaniment.context("missing accompaniment model")?),
    )?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    output.write_all(&[1])?;
    output.flush()?;
    loop {
        let len = match read_i32(&mut input) {
            Ok(len) => len,
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        ensure!(
            (0..=FETCH_LIMIT as i32).contains(&len),
            "invalid audio byte count"
        );
        let mut bytes = vec![0; len as usize];
        input.read_exact(&mut bytes)?;
        let (onset, duration) = engine.analyze(bytes)?.unwrap_or((-1, -1));
        output.write_all(&onset.to_le_bytes())?;
        output.write_all(&duration.to_le_bytes())?;
        output.flush()?;
    }
}
