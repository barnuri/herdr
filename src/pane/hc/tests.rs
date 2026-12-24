use super::*;
use tokio::io::{duplex, split};

#[test]
fn only_explicit_local_targets_select_hc() {
    assert_eq!(target(&attach_command("t7").unwrap()).unwrap(), Some("t7"));
    assert_eq!(
        target(&["hc".into(), "attach".into(), "t7".into()]).unwrap(),
        None
    );
    assert!(target(&[ATTACH.into()]).is_err());
    for invalid in ["", "--help", "box/t7", "a b", "t7\n"] {
        assert!(attach_command(invalid).is_err(), "{invalid:?}");
    }
}

#[tokio::test]
async fn oversized_frames_fail_before_allocation() {
    let mut header = vec![0; 5];
    header.extend_from_slice(&(MAX_FRAME as u32 + 1).to_le_bytes());
    assert_eq!(
        read_frame(&mut header.as_slice()).await.unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[tokio::test]
async fn detach_drops_only_the_viewer_after_resize() {
    let (client, mut core) = duplex(256);
    let (r, w) = split(client);
    let (tx, rx) = mpsc::channel(8);
    let task = tokio::spawn(async move {
        stream(r, w, 4, AUTOMATIC_INPUT, rx, |_| unreachable!())
            .await
            .unwrap();
    });
    let viewer = Attachment { tx, task };
    viewer.resize(24, 120, vec![]);
    tokio::time::timeout(Duration::from_secs(3), async {
        assert_eq!(
            read_frame(&mut core).await.unwrap(),
            (4, RESIZE, vec![120, 0, 24, 0])
        );
        viewer.detach();
        let mut tail = Vec::new();
        core.read_to_end(&mut tail).await.unwrap();
        assert!(tail.is_empty());
        assert!(viewer.input(Bytes::from_static(b"late")).is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn attach_only_requests_a_view_and_streams_both_ways() {
    let (client, peer) = duplex(4096);
    let (r, mut w) = split(client);
    let mut reader = BufReader::new(r);
    let (tx, rx) = mpsc::channel(8);
    let mut screen = Vec::new();
    let client = async {
        let (channel, automatic) = handshake(&mut reader, &mut w, json!({"terminal":"t7"}))
            .await
            .unwrap();
        stream(reader, w, channel, automatic, rx, |bytes| {
            screen.extend_from_slice(bytes);
            PtyReadResult {
                terminal_responses: vec![Bytes::from_static(b"reply")],
            }
        })
        .await
        .unwrap();
    };
    let server = async move {
        let (r, mut w) = split(peer);
        let mut r = BufReader::new(r);
        let mut line = String::new();
        r.read_line(&mut line).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap()["params"]["framed"],
            true
        );
        w.write_all(b"{\"result\":{\"generation\":1}}\n")
            .await
            .unwrap();
        let (channel, kind, request) = read_frame(&mut r).await.unwrap();
        assert_eq!((channel, kind), (0, DATA));
        let request: Value = serde_json::from_slice(&request).unwrap();
        assert_eq!(request["method"], "terminal.attach");
        assert_eq!(request["params"]["terminal"], "t7");
        write_frame(
            &mut w,
            0,
            DATA,
            br#"{"id":1,"result":{"channel":8,"automatic_input":true}}"#,
        )
        .await
        .unwrap();
        assert_eq!(
            read_frame(&mut r).await.unwrap(),
            (8, CREDIT, WINDOW.to_le_bytes().to_vec())
        );
        write_frame(&mut w, 7, DATA, b"other").await.unwrap();
        write_frame(&mut w, 8, DATA, b"visible").await.unwrap();
        assert_eq!(
            read_frame(&mut r).await.unwrap(),
            (8, AUTOMATIC_INPUT, b"reply".to_vec())
        );
        assert_eq!(
            read_frame(&mut r).await.unwrap(),
            (8, CREDIT, 7u32.to_le_bytes().to_vec())
        );
        tx.send(Outbound::Frame(DATA, Bytes::from_static(b"typed")))
            .await
            .unwrap();
        assert_eq!(
            read_frame(&mut r).await.unwrap(),
            (8, DATA, b"typed".to_vec())
        );
        write_frame(&mut w, 8, CLOSE, b"").await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(client, server)
    })
    .await
    .unwrap();
    assert_eq!(screen, b"visible");
}
