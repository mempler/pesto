//! Drive the session over framed DAP and a second, independent protobuf socket.
use std::io::BufReader;
use std::net::TcpListener;
use std::net::TcpStream;
use std::thread;
use std::time::Duration;

use pesto_bazel::debug_client::read_delimited_message;
use pesto_bazel::debug_client::write_delimited_message;
use pesto_bazel::starlark_debugging::DebugEvent;
use pesto_bazel::starlark_debugging::DebugRequest;
use pesto_bazel::starlark_debugging::debug_event::Payload;
use serde_json::Value;
use serde_json::json;

use super::protocol::read_dap_message;
use super::protocol::write_dap_message;
use super::session;

pub(super) fn listen() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").unwrap()
}

pub(super) struct Editor {
    rx: BufReader<TcpStream>,
    pub(super) worker: thread::JoinHandle<()>,
    sequence: i64,
    request: i64,
}

impl Editor {
    pub(super) fn new(options: Value) -> Self {
        let listener = listen();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        socket.set_nodelay(true).unwrap();
        let (writer, _) = listener.accept().unwrap();
        writer.set_nodelay(true).unwrap();
        let reader = BufReader::new(writer.try_clone().unwrap());
        let worker =
            thread::spawn(move || session::run(reader, writer, "bazel".to_owned()).unwrap());
        let mut this = Self {
            rx: BufReader::new(socket),
            worker,
            request: 0,
            sequence: 0,
        };
        this.send("initialize", options);
        assert_eq!(this.response()["success"], true);
        this
    }

    pub(super) fn send(&mut self, command: &str, arguments: Value) {
        self.request += 1;
        write_dap_message(
            self.rx.get_mut(),
            &json!({
                "type":"request","seq":self.request,"command":command,"arguments":arguments
            }),
        )
        .unwrap();
    }

    pub(super) fn next(&mut self) -> Value {
        let message = read_dap_message(&mut self.rx)
            .unwrap()
            .expect("unexpected EOF");
        self.sequence += 1;
        assert_eq!(message["seq"], self.sequence, "{message}");
        message
    }

    pub(super) fn response(&mut self) -> Value {
        loop {
            let msg = self.next();
            if msg["request_seq"] == self.request {
                return msg;
            }
        }
    }

    pub(super) fn attach(&mut self, mut args: Value) -> TcpStream {
        let listener = listen();
        args["port"] = json!(listener.local_addr().unwrap().port());
        self.send("attach", args);
        assert_eq!(self.response()["success"], true);
        assert_eq!(self.next()["event"], "initialized");
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        socket
    }

    pub(super) fn disconnect(mut self) {
        self.send("disconnect", json!({}));
        assert_eq!(self.response()["success"], true);
        self.worker.join().unwrap();
    }
}

pub(super) fn request(socket: &mut TcpStream) -> DebugRequest {
    read_delimited_message(socket).unwrap().unwrap()
}

pub(super) fn event(socket: &mut TcpStream, seq: i64, payload: Payload) {
    write_delimited_message(
        socket,
        &DebugEvent {
            sequence_number: seq,
            payload: Some(payload),
        },
    )
    .unwrap();
}
