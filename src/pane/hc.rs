use super::{AppEvent, PaneId, PtyReadResult};
use bytes::Bytes;
use serde_json::{json, Value};
use std::io;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

const ATTACH: &str = "herdr:hc-attach";
const DATA: u8 = 0;
const CREDIT: u8 = 1;
const CLOSE: u8 = 2;
const RESIZE: u8 = 3;
const AUTOMATIC_INPUT: u8 = 6;
const MAX_FRAME: usize = 16 * 1024 * 1024;
const WINDOW: u32 = 1024 * 1024;

#[cfg(test)]
mod tests;

pub(crate) fn attach_command(id: &str) -> io::Result<Vec<String>> {
    validate(id)?;
    Ok(vec![ATTACH.into(), id.into()])
}

fn validate(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id.starts_with('-')
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a local hc terminal id or name",
        ));
    }
    Ok(())
}

pub(crate) fn target(argv: &[String]) -> io::Result<Option<&str>> {
    if argv.first().is_none_or(|arg| arg != ATTACH) {
        return Ok(None);
    }
    let [_, id] = argv else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected one hc terminal id",
        ));
    };
    validate(id)?;
    Ok(Some(id))
}

#[cfg(unix)]
pub(super) fn no_handoff() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "detach hc tabs before live handoff",
    )
}

type Reply = std::sync::mpsc::Sender<io::Result<()>>;
enum Outbound {
    Frame(u8, Bytes),
    Submit {
        text: Bytes,
        enter: Bytes,
        delay: Duration,
        deadline: Option<Instant>,
        reply: Reply,
    },
}

pub(super) struct Attachment {
    tx: mpsc::Sender<Outbound>,
    task: tokio::task::JoinHandle<()>,
}

impl Attachment {
    pub(super) fn detach(&self) {
        self.task.abort();
    }

    pub(super) fn input(&self, bytes: Bytes) -> Result<(), mpsc::error::TrySendError<Bytes>> {
        self.tx
            .try_reserve()
            .map(|permit| permit.send(Outbound::Frame(DATA, bytes.clone())))
            .map_err(|err| match err {
                mpsc::error::TrySendError::Closed(_) => mpsc::error::TrySendError::Closed(bytes),
                mpsc::error::TrySendError::Full(_) => mpsc::error::TrySendError::Full(bytes),
            })
    }

    pub(super) fn respond(&self, response: impl FnOnce() -> Option<Bytes>) {
        if let Some(bytes) = response() {
            self.control(AUTOMATIC_INPUT, bytes);
        }
    }

    fn control(&self, kind: u8, bytes: Bytes) {
        if self.tx.try_send(Outbound::Frame(kind, bytes)).is_err() {
            tracing::warn!(kind, "hc control queue full or disconnected");
        }
    }

    pub(super) fn resize(&self, rows: u16, cols: u16, responses: Vec<Bytes>) {
        self.control(
            RESIZE,
            [cols.to_le_bytes(), rows.to_le_bytes()].concat().into(),
        );
        for bytes in responses {
            self.control(AUTOMATIC_INPUT, bytes);
        }
    }

    pub(super) fn submit(
        &self,
        text: Bytes,
        enter: Bytes,
        delay: Duration,
        deadline: Option<Instant>,
    ) -> io::Result<std::sync::mpsc::Receiver<io::Result<()>>> {
        let (reply, rx) = std::sync::mpsc::channel();
        self.tx
            .try_send(Outbound::Submit {
                text,
                enter,
                delay,
                deadline,
                reply,
            })
            .map_err(|_| io::Error::other("hc input queue full or disconnected"))?;
        Ok(rx)
    }
}

pub(super) struct Connection {
    child: Child,
    params: Value,
}

impl Connection {
    pub(super) fn connect(target: String, rows: u16, cols: u16) -> io::Result<Self> {
        let child = Command::new(crate::hc_sync::hc_binary())
            .arg("connect")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| io::Error::new(e.kind(), format!("cannot start hc connect: {e}")))?;
        Ok(Self {
            child,
            params: json!({"terminal":target,"rows":rows,"cols":cols,"history":2000}),
        })
    }

    pub(super) fn start(
        self,
        pane_id: PaneId,
        on_read: impl FnMut(&[u8]) -> PtyReadResult + Send + 'static,
        events: mpsc::Sender<AppEvent>,
    ) -> Attachment {
        let (tx, rx) = mpsc::channel(256);
        let task = tokio::spawn(async move {
            let exit_reason = match self.run(rx, on_read).await {
                Ok(()) => crate::platform::ChildExitReason::Exited,
                Err(error) => {
                    tracing::warn!(pane = pane_id.raw(), %error, "hc attachment failed");
                    crate::platform::ChildExitReason::WaitFailed
                }
            };
            let _ = events
                .send(AppEvent::PaneDied {
                    pane_id,
                    exit_reason,
                })
                .await;
        });
        Attachment { tx, task }
    }

    async fn run(
        mut self,
        rx: mpsc::Receiver<Outbound>,
        on_read: impl FnMut(&[u8]) -> PtyReadResult,
    ) -> io::Result<()> {
        let mut input = self
            .child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing hc stdin"))?;
        let mut output = BufReader::new(
            self.child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("missing hc stdout"))?,
        );
        let (channel, automatic) = tokio::time::timeout(
            Duration::from_secs(5),
            handshake(&mut output, &mut input, self.params),
        )
        .await??;
        stream(output, input, channel, automatic, rx, on_read).await
    }
}

async fn handshake(
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
    params: Value,
) -> io::Result<(u32, u8)> {
    writer
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"hello\",\"params\":{\"framed\":true}}\n",
        )
        .await?;
    let mut line = Vec::new();
    reader
        .take(MAX_FRAME as u64)
        .read_until(b'\n', &mut line)
        .await?;
    let hello: Value = serde_json::from_slice(&line)?;
    if hello["result"]["generation"] != 1 {
        return Err(io::Error::other("expected hc generation 1"));
    }
    let request = json!({"jsonrpc":"2.0","method":"terminal.attach","id":1,"params":params});
    write_frame(writer, 0, DATA, request.to_string().as_bytes()).await?;
    let (id, kind, bytes) = read_frame(reader).await?;
    let reply: Value = serde_json::from_slice(&bytes)?;
    if id != 0 || kind != DATA || reply["id"] != 1 {
        return Err(io::Error::other("invalid hc attach response"));
    }
    if let Some(message) = reply["error"]["message"].as_str() {
        return Err(io::Error::other(format!("hc attach: {message}")));
    }
    let channel = reply["result"]["channel"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v != 0)
        .ok_or_else(|| io::Error::other("missing hc channel"))?;
    let automatic = if reply["result"]["automatic_input"] == true {
        AUTOMATIC_INPUT
    } else {
        DATA
    };
    write_frame(writer, channel, CREDIT, &WINDOW.to_le_bytes()).await?;
    Ok((channel, automatic))
}

async fn read_frame(reader: &mut (impl AsyncRead + Unpin)) -> io::Result<(u32, u8, Vec<u8>)> {
    let channel = reader.read_u32_le().await?;
    let kind = reader.read_u8().await?;
    let len = reader.read_u32_le().await? as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "hc frame exceeds limit",
        ));
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    Ok((channel, kind, bytes))
}

async fn write_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    channel: u32,
    kind: u8,
    bytes: &[u8],
) -> io::Result<()> {
    let len = u32::try_from(bytes.len()).map_err(io::Error::other)?;
    writer.write_u32_le(channel).await?;
    writer.write_u8(kind).await?;
    writer.write_u32_le(len).await?;
    writer.write_all(bytes).await
}

async fn stream(
    mut reader: impl AsyncRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
    channel: u32,
    automatic: u8,
    mut rx: mpsc::Receiver<Outbound>,
    mut on_read: impl FnMut(&[u8]) -> PtyReadResult,
) -> io::Result<()> {
    let (tx, mut replies) = mpsc::channel(64);
    let read = async move {
        loop {
            let (id, kind, bytes) = read_frame(&mut reader).await?;
            if id != channel {
                continue;
            }
            if kind == CLOSE {
                return Ok(());
            }
            if kind != DATA {
                continue;
            }
            let result = on_read(&bytes);
            for response in result.terminal_responses {
                tx.send((automatic, response))
                    .await
                    .map_err(io::Error::other)?;
            }
            tx.send((
                CREDIT,
                Bytes::copy_from_slice(&(bytes.len() as u32).to_le_bytes()),
            ))
            .await
            .map_err(io::Error::other)?;
        }
    };
    let write = async move {
        loop {
            let next = tokio::select! {
                Some((kind, bytes)) = replies.recv() => Outbound::Frame(kind, bytes),
                item = rx.recv() => match item { Some(item) => item, None => return Ok(()) },
            };
            match next {
                Outbound::Frame(kind, bytes) => {
                    let kind = if kind == AUTOMATIC_INPUT {
                        automatic
                    } else {
                        kind
                    };
                    write_frame(&mut writer, channel, kind, &bytes).await?;
                }
                Outbound::Submit {
                    text,
                    enter,
                    delay,
                    deadline,
                    reply,
                } => {
                    if deadline.is_some_and(|end| Instant::now() + delay >= end) {
                        let _ = reply.send(Err(io::ErrorKind::TimedOut.into()));
                        continue;
                    }
                    write_frame(&mut writer, channel, DATA, &text).await?;
                    tokio::time::sleep(delay).await;
                    write_frame(&mut writer, channel, DATA, &enter).await?;
                    let _ = reply.send(Ok(()));
                }
            }
        }
    };
    tokio::select! { result = read => result, result = write => result }
}
