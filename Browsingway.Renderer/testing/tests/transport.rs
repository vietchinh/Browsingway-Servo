//! Windows transport checks: exactly what the renderer relies on. Named pipes opened as plain
//! files (with the plugin's server side emulated here), framed FlatBuffers both ways,
//! broken-pipe detection when the plugin dies, and named shared memory.
#![cfg(windows)]

use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter};
use std::sync::atomic::Ordering;
use std::thread;

use bw_ffi::shm::SharedMemory;
use bw_protocol::{FocusMessage, RpcCall, read_message, write_message};
use bw_testing::PipeServers;

fn focus(n: u8) -> RpcCall {
    RpcCall {
        focus: Some(Box::new(FocusMessage { guid: vec![n; 16], focused: n % 2 == 0 })),
        ..Default::default()
    }
}

#[test]
fn named_pipes_carry_framed_messages_and_report_disconnects() {
    let servers = PipeServers::create(&format!("test-{}", std::process::id())).unwrap();

    // "Renderer": opens both pipes like src/ipc.rs and echoes every message.
    let (a, b) = (servers.to_renderer.clone(), servers.to_plugin.clone());
    let renderer = thread::spawn(move || {
        let mut reader = BufReader::new(File::open(&a).unwrap());
        let mut writer = BufWriter::new(OpenOptions::new().write(true).open(&b).unwrap());
        let mut echoed = 0;
        while let Some(call) = read_message(&mut reader).unwrap() {
            write_message(&mut writer, &call).unwrap();
            echoed += 1;
        }
        echoed // read_message returned None: the plugin went away
    });

    // "Plugin": the server ends.
    let (out, input) = servers.accept().unwrap();
    let (mut out, mut input) = (BufWriter::new(out), BufReader::new(input));
    for n in 0..200u8 {
        write_message(&mut out, &focus(n)).unwrap();
        assert_eq!(read_message(&mut input).unwrap(), Some(focus(n)));
    }
    drop(out); // the game "crashes": the renderer must notice
    assert_eq!(renderer.join().unwrap(), 200);
}

#[test]
fn named_shared_memory() {
    let name = format!("bw-test-shm-{}", std::process::id());
    let producer = SharedMemory::create(&name).unwrap();
    let consumer = SharedMemory::open(&name).unwrap();
    producer.words()[1].store(0x102, Ordering::Release);
    assert_eq!(consumer.words()[1].swap(2, Ordering::AcqRel), 0x102);
    assert_eq!(producer.words()[1].load(Ordering::Acquire), 2);
}
