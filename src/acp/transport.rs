//! 只做行长度限制，消息解析、请求关联和反向调用均由官方运行库处理。
use agent_client_protocol::Lines;
use std::io;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const MAX_LINE: usize = 8 * 1024 * 1024;

pub(super) fn stdio() -> Lines<
    impl futures::Sink<String, Error = io::Error> + Send,
    impl futures::Stream<Item = io::Result<String>> + Send,
> {
    let read =
        futures::stream::try_unfold(BufReader::new(tokio::io::stdin()), |mut input| async move {
            let mut line = String::new();
            let n = (&mut input)
                .take((MAX_LINE + 1) as u64)
                .read_line(&mut line)
                .await?;
            if n == 0 {
                return Ok(None);
            }
            if n > MAX_LINE || !line.ends_with('\n') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid ACP input frame",
                ));
            }
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
            Ok(Some((line, input)))
        });
    let write = futures::sink::unfold(tokio::io::stdout(), |mut out, line: String| async move {
        if line.len() >= MAX_LINE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversize ACP output",
            ));
        }
        out.write_all(line.as_bytes()).await?;
        out.write_all(b"\n").await?;
        out.flush().await?;
        Ok(out)
    });
    Lines::new(write, read)
}
