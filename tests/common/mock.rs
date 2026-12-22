use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const ANTHROPIC: &str = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_mock","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":0}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello from mock."}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":4}}

event: message_stop
data: {"type":"message_stop"}

"#;

const OPENAI: &str = r#"event: response.created
data: {"type":"response.created","response":{"id":"resp_mock","object":"response","status":"in_progress","model":"gpt-5","output":[]}}

event: response.output_item.added
data: {"type":"response.output_item.added","output_index":0,"item":{"id":"msg_mock","type":"message","role":"assistant","status":"in_progress","content":[]}}

event: response.content_part.added
data: {"type":"response.content_part.added","item_id":"msg_mock","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}

event: response.output_text.delta
data: {"type":"response.output_text.delta","item_id":"msg_mock","output_index":0,"content_index":0,"delta":"Hello from mock."}

event: response.output_text.done
data: {"type":"response.output_text.done","item_id":"msg_mock","output_index":0,"content_index":0,"text":"Hello from mock."}

event: response.content_part.done
data: {"type":"response.content_part.done","item_id":"msg_mock","output_index":0,"content_index":0,"part":{"type":"output_text","text":"Hello from mock.","annotations":[]}}

event: response.output_item.done
data: {"type":"response.output_item.done","output_index":0,"item":{"id":"msg_mock","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Hello from mock.","annotations":[]}]}}

event: response.completed
data: {"type":"response.completed","response":{"id":"resp_mock","object":"response","status":"completed","model":"gpt-5","output":[{"id":"msg_mock","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Hello from mock.","annotations":[]}]}],"usage":{"input_tokens":10,"output_tokens":4,"total_tokens":14,"input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}}}

"#;

/// The event stream for one tool call. `input` is the tool's JSON input.
pub fn tool_call(id: &str, name: &str, input: &str) -> String {
    format!(
        r#"event: message_start
data: {{"type":"message_start","message":{{"id":"msg_mock","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[],"stop_reason":null,"stop_sequence":null,"usage":{{"input_tokens":10,"output_tokens":0}}}}}}

event: content_block_start
data: {{"type":"content_block_start","index":0,"content_block":{{"type":"tool_use","id":"{id}","name":"{name}","input":{{}}}}}}

event: content_block_delta
data: {{"type":"content_block_delta","index":0,"delta":{{"type":"input_json_delta","partial_json":{input:?}}}}}

event: content_block_stop
data: {{"type":"content_block_stop","index":0}}

event: message_delta
data: {{"type":"message_delta","delta":{{"stop_reason":"tool_use","stop_sequence":null}},"usage":{{"output_tokens":4}}}}

event: message_stop
data: {{"type":"message_stop"}}

"#
    )
}

/// The Responses API event stream for one call of a tool in `namespace`.
pub fn function_call(id: &str, namespace: &str, name: &str, arguments: &str) -> String {
    format!(
        r#"event: response.created
data: {{"type":"response.created","response":{{"id":"resp_mock"}}}}

event: response.output_item.done
data: {{"type":"response.output_item.done","output_index":0,"item":{{"type":"function_call","call_id":"{id}","namespace":"{namespace}","name":"{name}","arguments":{arguments:?}}}}}

event: response.completed
data: {{"type":"response.completed","response":{{"id":"resp_mock","usage":{{"input_tokens":10,"output_tokens":4,"total_tokens":14,"input_tokens_details":{{"cached_tokens":0}},"output_tokens_details":{{"reasoning_tokens":0}}}}}}}}

"#
    )
}

pub struct Mock {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    stopping: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Mock {
    pub fn start() -> io::Result<Self> {
        Self::start_with(|_| None)
    }

    /// `reply` gets each `/v1/messages` and `/v1/responses` body and may answer with its own event
    /// stream. It may block: every request has its own thread.
    pub fn start_with(
        reply: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let address = listener.local_addr()?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopping);
        let worker = thread::spawn(move || {
            let (log, reply) = (&log, &reply);
            thread::scope(|scope| {
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { break };
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    scope.spawn(move || {
                        if let Err(error) = serve(stream, log, reply) {
                            eprintln!("mock HTTP error: {error}");
                        }
                    });
                }
            });
        });
        Ok(Self {
            address,
            requests,
            stopping,
            worker: Some(worker),
        })
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.address);
        self.worker.take().unwrap().join().unwrap();
    }
}

fn serve(
    mut stream: TcpStream,
    requests: &Mutex<Vec<String>>,
    reply: &impl Fn(&str) -> Option<String>,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(&mut stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let mut words = line.split_whitespace();
    let method = words.next().unwrap_or_default().to_owned();
    let path = words
        .next()
        .unwrap_or_default()
        .split('?')
        .next()
        .unwrap_or_default()
        .to_owned();
    let number = {
        let mut requests = requests.lock().unwrap();
        requests.push(format!("{method} {path}"));
        requests.len()
    };
    let mut length = 0;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((key, value)) = line.split_once(':')
            && key.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<u64>().map_err(io::Error::other)?;
        }
    }
    let mut request = Vec::new();
    reader.take(length).read_to_end(&mut request)?;
    let messages;
    let (status, content_type, body) = match (method.as_str(), path.as_str()) {
        ("POST", "/v1/messages" | "/v1/responses") => {
            let default = if path == "/v1/messages" {
                ANTHROPIC
            } else {
                OPENAI
            };
            // Claude Code merges messages that share an ID, so each reply gets its own.
            messages = reply(&String::from_utf8_lossy(&request))
                .unwrap_or_else(|| default.to_owned())
                .replace("msg_mock", &format!("msg_mock_{number}"));
            ("200 OK", "text/event-stream", messages.as_str())
        }
        ("POST", "/v1/messages/count_tokens") => {
            ("200 OK", "application/json", r#"{"input_tokens":10}"#)
        }
        _ => (
            "404 Not Found",
            "application/json",
            r#"{"error":{"message":"Unsupported mock endpoint"}}"#,
        ),
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    Ok(())
}
