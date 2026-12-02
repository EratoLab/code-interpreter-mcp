use super::*;
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

#[cfg(unix)]
use super::shared_input::{self, InputStore};
pub(super) fn settings(config: &AppConfig) -> serde_json::Value {
    serde_json::json!({
        "asset_dir": config.asset_dir,
        "input_capacity": config.input_limits.max_total_file_kb * 1024,
        "workers": {"memory_limit_mb": config.workers.memory_limit_mb},
        "allowed_hosts": config.allowed_hosts,
        "runtime_package_installation": config.runtime_package_installation,
        "runtime_package_installation_allowed_hosts": config.runtime_package_installation_allowed_hosts,
        "preinstall_packages": config.preinstall_packages,
        "package_cache_dir": config.package_cache_dir(),
    })
}

const FATAL_OOM_EXIT: i32 = 86;

// V8 invokes this on its fatal path. Exit without allocating, unwinding or flushing.
pub(super) unsafe extern "C" fn fatal_oom(_: *const std::ffi::c_char, _: &v8::OomDetails) {
    #[cfg(unix)]
    unsafe {
        libc::_exit(FATAL_OOM_EXIT)
    }
    #[cfg(not(unix))]
    std::process::exit(FATAL_OOM_EXIT)
}

// stdout/stderr and the result are capped by bootstrap.js. Also bound
// traceback and filename metadata before buffering a child response.
const MAX_METADATA: u64 = 16 * 1024 * 1024;
const MAX_OUTPUT_FILE_BASE64: usize = (10usize * 1024 * 1024).div_ceil(3) * 4;
const MAX_TOTAL_OUTPUT_BASE64: usize = (50usize * 1024 * 1024).div_ceil(3) * 4 + 64 * 4;

const READY: &str = "interpreter-ready";
type Control = std::result::Result<(), String>;

fn send_control(out: &mut impl Write, result: Control) -> Result<()> {
    serde_json::to_writer(&mut *out, &result)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

pub(crate) fn worker_main() -> Result<()> {
    let mut input = BufReader::new(std::io::stdin());
    let mut out = std::io::stdout().lock();
    writeln!(out, "{READY}")?;
    out.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    let (settings, warm): (serde_json::Value, bool) = serde_json::from_str(&line)?;
    #[cfg(test)]
    let fixture_addr = settings
        .get("fixture_addr")
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()?;
    #[cfg(unix)]
    let store = shared_input::inherited()?;
    // Reading independently detects parent exit during initialization and execution.
    let (requests, received) = mpsc::sync_channel(0);
    std::thread::spawn(move || {
        loop {
            let frame = read_request(
                &mut input,
                #[cfg(unix)]
                &store,
            );
            match frame {
                Ok(Some(request)) => {
                    if requests.send(request).is_err() {
                        return;
                    }
                }
                Ok(None) => std::process::exit(0),
                Err(error) => {
                    eprintln!("Invalid worker request: {error:#}");
                    std::process::exit(1);
                }
            }
        }
    });
    #[cfg(test)]
    let fatal_pressure = settings["test_fatal_pressure"].as_bool().unwrap_or(false);
    let settings = serde_json::from_value(settings)?;
    let client = || {
        #[cfg(test)]
        if let Some(addr) = fixture_addr {
            return super::tests::https_fixture::client_for(addr);
        }
        reqwest::Client::builder()
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let init = || -> Result<_> {
        let mut config = RuntimeConfig::new(&settings, client)?;
        ensure_assets(&config.asset_dir)?;
        if !config.preinstall_packages.is_empty() {
            config.package_layer = Some(Arc::new(
                rt.block_on(load_or_create_package_layer(config.clone()))?,
            ));
        }
        let prepared = if warm {
            Some(rt.block_on(create_initialized_isolate(&config, false))?)
        } else {
            None
        };
        Ok((config, prepared))
    };
    let (config, mut prepared) = match init() {
        Ok(value) => value,
        Err(error) => return send_control(&mut out, Err(format!("{error:#}"))),
    };
    send_control(&mut out, Ok(()))?;
    for request in received {
        let isolate = match prepared.take() {
            Some(runtime) => Ok(runtime),
            None => rt.block_on(create_initialized_isolate(&config, false)),
        };
        if !warm {
            out.write_all(&[u8::from(isolate.is_ok())])?;
            out.flush()?;
        }
        match isolate {
            Ok(mut isolate) => {
                #[cfg(test)]
                if fatal_pressure {
                    isolate.remove_near_heap_limit_callback(config.memory_limit_bytes);
                }
                let output = rt
                    .block_on(execute_python(
                        &mut isolate,
                        request,
                        Arc::new(AtomicBool::new(false)),
                    ))
                    .unwrap_or_else(termination_output);
                // The result owns its data. Deliver it before destroying V8;
                // the separate ready acknowledgement protects input-store reuse.
                send_output(&mut out, output)?;
            }
            Err(error) => send_output(&mut out, termination_output(error))?,
        }
        if warm {
            match rt.block_on(create_initialized_isolate(&config, false)) {
                Ok(runtime) => prepared = Some(runtime),
                Err(error) => return send_control(&mut out, Err(format!("{error:#}"))),
            }
        }
        send_control(&mut out, Ok(()))?;
    }
    Ok(())
}

fn send_output(mut out: &mut impl Write, mut result: RunPythonCodeOutput) -> Result<()> {
    // Keep large Base64 outputs out of the JSON metadata frame as well.
    let contents: Vec<_> = result
        .files
        .iter_mut()
        .map(|f| std::mem::take(&mut f.content_base64))
        .collect();
    serde_json::to_writer(&mut out, &result)?;
    out.write_all(b"\n")?;
    for content in contents {
        out.write_all(&(content.len() as u64).to_le_bytes())?;
        out.write_all(content.as_bytes())?;
    }
    out.flush()?;
    Ok(())
}

fn read_request(
    input: &mut impl BufRead,
    #[cfg(unix)] store: &std::fs::File,
) -> Result<Option<RuntimeRequest>> {
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut request: RuntimeRequest = serde_json::from_str(&line)?;
    #[cfg(unix)]
    let mut offset = 0;
    for file in &mut request.files {
        let mut size = [0; 8];
        input.read_exact(&mut size)?;
        let len = usize::try_from(u64::from_le_bytes(size))?;
        #[cfg(unix)]
        if len >= shared_input::MAPPED_FILE_MIN {
            // The parent publishes this frame after writing the range, and reuses
            // it only after the child acknowledges isolate disposal.
            file.data = FileData::Mapped(unsafe {
                memmap2::MmapOptions::new()
                    .offset(offset)
                    .len(len)
                    .map_mut(store)?
            });
            offset += len as u64;
            continue;
        }
        let mut bytes = vec![0; len];
        input.read_exact(&mut bytes)?;
        file.data = FileData::Bytes(bytes);
    }
    Ok(Some(request))
}

struct Process {
    #[cfg(unix)]
    store: InputStore,
    child: Child,
    input: tokio::io::BufWriter<ChildStdin>,
    output: tokio::io::BufReader<ChildStdout>,
}

impl Process {
    async fn start(settings: &serde_json::Value, warm: bool) -> Result<Self> {
        let mut cmd = Command::new(std::env::current_exe()?);
        #[cfg(not(test))]
        cmd.arg("--interpreter-worker");
        #[cfg(test)]
        cmd.env("ERMCP_TEST_WORKER", "1").args([
            "--exact",
            "runtime::subprocess::worker_entry",
            "--ignored",
            "--nocapture",
        ]);
        #[cfg(unix)]
        let store = InputStore::new(
            &mut cmd,
            settings["input_capacity"]
                .as_u64()
                .context("missing input capacity")?,
        )?;
        let mut child = cmd
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut proc = Self {
            #[cfg(unix)]
            store,
            input: tokio::io::BufWriter::new(child.stdin.take().unwrap()),
            output: tokio::io::BufReader::new(child.stdout.take().unwrap()),
            child,
        };
        let mut line = String::new();
        loop {
            line.clear();
            if proc.output.read_line(&mut line).await? == 0 {
                bail!("worker exited during startup");
            }
            if line.trim_end().ends_with(READY) {
                break;
            }
        }
        let mut message = serde_json::to_vec(&(settings, warm))?;
        message.push(b'\n');
        proc.input.write_all(&message).await?;
        proc.input.flush().await?;
        proc.control().await?;
        Ok(proc)
    }

    async fn control(&mut self) -> Result<()> {
        let mut line = String::new();
        if self.output.read_line(&mut line).await? == 0 {
            bail!("worker exited during initialization");
        }
        serde_json::from_str::<Control>(&line)?.map_err(anyhow::Error::msg)
    }

    async fn execute(
        &mut self,
        request: RuntimeRequest,
        warm: bool,
        state: &mut app_metrics::WorkerState,
        execution_start: &mut Instant,
    ) -> Result<RunPythonCodeOutput> {
        let mut metadata = serde_json::to_vec(&request)?;
        metadata.push(b'\n');
        self.input.write_all(&metadata).await?;
        #[cfg(unix)]
        let mut offset = 0;
        for file in request.files {
            #[cfg(unix)]
            if let FileData::Encoded {
                content: encoded,
                len,
            } = file.data
            {
                self.store.decode(encoded, len, offset)?;
                offset += len as u64;
                self.input.write_u64_le(len as u64).await?;
                continue;
            }
            let FileData::Bytes(bytes) = file.data else {
                bail!("unexpected input mapping in parent");
            };
            self.input.write_u64_le(bytes.len() as u64).await?;
            self.input.write_all(&bytes).await?;
        }
        self.input.flush().await?;
        if !warm {
            state.set("initializing");
            let init = Instant::now();
            let success = self.output.read_u8().await? == 1;
            record_init("on_demand", init, success);
            state.set("executing");
            *execution_start = Instant::now();
        }
        let mut line = Vec::new();
        let mut frame = (&mut self.output).take(MAX_METADATA);
        if frame.read_until(b'\n', &mut line).await? == 0 {
            bail!("worker closed its response pipe");
        }
        anyhow::ensure!(
            line.last() == Some(&b'\n'),
            "incomplete or oversized worker response"
        );
        let mut result: RunPythonCodeOutput = serde_json::from_slice(&line)?;
        anyhow::ensure!(result.files.len() <= 64, "too many worker output files");
        let mut remaining = MAX_TOTAL_OUTPUT_BASE64;
        for file in &mut result.files {
            let len = usize::try_from(self.output.read_u64_le().await?)?;
            anyhow::ensure!(
                len <= MAX_OUTPUT_FILE_BASE64 && len <= remaining,
                "oversized worker output file"
            );
            remaining -= len;
            let mut bytes = vec![0; len];
            self.output.read_exact(&mut bytes).await?;
            file.content_base64 = String::from_utf8(bytes)?;
        }
        Ok(result)
    }
}

#[cfg(test)]
#[test]
#[ignore = "child process entry point"]
fn worker_entry() {
    if std::env::var_os("ERMCP_TEST_WORKER").is_some() {
        worker_main().unwrap();
    }
}

fn record_init(phase: &'static str, start: Instant, success: bool) {
    let outcome = if success {
        "success"
    } else {
        "runtime_failure"
    };
    metrics::histogram!(app_metrics::INIT, "phase" => phase, "outcome" => outcome)
        .record(start.elapsed().as_secs_f64());
}

pub(super) fn supervise(
    queue: Arc<WorkerQueue>,
    settings: &serde_json::Value,
    warm: bool,
    started: oneshot::Sender<Result<(), String>>,
) {
    let mut guard = WorkerGuard::new(queue.clone());
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            let _ = started.send(Err(error.to_string()));
            return;
        }
    };
    let mut started = Some(started);
    let mut failures = 0;
    while !queue.stopping.load(Ordering::Acquire) {
        guard.1.set("initializing");
        let init = Instant::now();
        let process = rt.block_on(async {
            tokio::time::timeout(INITIALIZATION_TIMEOUT, Process::start(settings, warm)).await?
        });
        if warm {
            record_init("startup", init, process.is_ok());
        }
        if let Some(tx) = started.take() {
            let _ = tx.send(
                process
                    .as_ref()
                    .map(|_| ())
                    .map_err(|e| format!("worker startup failed: {e:#}")),
            );
            if process.is_err() {
                return;
            }
        }
        let mut process = match process {
            Ok(proc) => proc,
            Err(error) => {
                failures += 1;
                eprintln!("Replacement worker initialization failed: {error:#}");
                if failures >= 3 {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100 * failures));
                continue;
            }
        };
        failures = 0;
        let mut cancelled = false;
        loop {
            guard.1.set("idle");
            let Some(job) = queue.next_while(|| matches!(process.child.try_wait(), Ok(None)))
            else {
                break;
            };
            guard.1.set("executing");
            let mut start = Instant::now();
            let timeout = Duration::from_millis(job.request.timeout_ms) + INITIALIZATION_TIMEOUT;
            let response = rt.block_on(async {
                tokio::select! {
                    value = process.execute(job.request, warm, &mut guard.1, &mut start) => value,
                    _ = async { while !job.cancelled.load(Ordering::Acquire) { tokio::time::sleep(Duration::from_millis(10)).await; } } => bail!("execution was cancelled"),
                    _ = tokio::time::sleep(timeout) => bail!("worker exceeded its initialization and execution deadline"),
                }
            });
            let failed = response.is_err();
            let output = response.unwrap_or_else(|error| {
                if job.cancelled.load(Ordering::Acquire) {
                    cancelled = true;
                    RunPythonCodeOutput::failure(
                        "cancelled",
                        "Execution was cancelled",
                        None,
                        false,
                    )
                } else {
                    let status = rt.block_on(async {
                        tokio::time::timeout(Duration::from_millis(100), process.child.wait())
                            .await
                            .ok()?
                            .ok()
                    });
                    if status.and_then(|s| s.code()) == Some(FATAL_OOM_EXIT) {
                        return RunPythonCodeOutput::failure(
                            "memory_limit",
                            "V8 exhausted memory in the Python worker",
                            None,
                            false,
                        );
                    }
                    RunPythonCodeOutput::runtime(format!(
                        "Python worker failed during execution ({error:#}){}",
                        status.map(|s| format!(": {s}")).unwrap_or_default()
                    ))
                }
            });
            metrics::histogram!(app_metrics::EXECUTION, "outcome" => output.outcome())
                .record(start.elapsed().as_secs_f64());
            let _ = job.response.send(output);
            if failed || queue.stopping.load(Ordering::Acquire) {
                break;
            }
            guard.1.set("initializing");
            let init = Instant::now();
            let ready = rt.block_on(async {
                tokio::time::timeout(INITIALIZATION_TIMEOUT, process.control()).await
            });
            if warm {
                record_init("replenishment", init, matches!(ready, Ok(Ok(()))));
            }
            if !matches!(ready, Ok(Ok(()))) {
                eprintln!("Worker failed to become ready after execution: {ready:?}");
                break;
            }
        }
        let _ = rt.block_on(process.child.kill());
        if !cancelled && !queue.stopping.load(Ordering::Acquire) {
            metrics::counter!(app_metrics::EXITS).increment(1);
        }
    }
}
