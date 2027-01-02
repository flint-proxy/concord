use super::*;

const WINDOW: usize = CHROMIUM_STREAM_WINDOW as usize;

async fn drain(mut body: RecvStream) -> usize {
    let mut read = 0;
    while let Some(data) = body.data().await {
        let data = data.unwrap();
        read += data.len();
        body.flow_control().release_capacity(data.len()).unwrap();
    }
    read
}

async fn read_frame(far: &mut DuplexStream) -> (u8, u8, u32, Vec<u8>) {
    let mut header = [0; 9];
    far.read_exact(&mut header).await.unwrap();
    let length = u32::from_be_bytes([0, header[0], header[1], header[2]]) as usize;
    let stream = u32::from_be_bytes(header[5..].try_into().unwrap());
    let mut payload = vec![0; length];
    far.read_exact(&mut payload).await.unwrap();
    (header[3], header[4], stream, payload)
}

async fn write_data(far: &mut DuplexStream, mut size: usize) {
    while size > 0 {
        let chunk = size.min(16_384);
        let length = u32::try_from(chunk).unwrap().to_be_bytes();
        let header = [length[1], length[2], length[3], 0, 0, 0, 0, 0, 1];
        far.write_all(&header).await.unwrap();
        far.write_all(&vec![0; chunk]).await.unwrap();
        size -= chunk;
    }
}

#[tokio::test]
async fn a_chromium_client_sends_its_settings_and_connection_window() {
    let (near, mut far) = duplex(1 << 16);
    let builder = chromium_builder(0, None);
    let (_sender, conn) = handshake_split(&builder, Box::new(near)).await.unwrap();
    tokio::spawn(conn);
    far.read_exact(&mut [0; 24]).await.unwrap();
    let chromium: [(u16, u32); 4] = [(1, 65_536), (2, 0), (4, 6_291_456), (6, 262_144)];
    let settings =
        chromium.map(|(id, value)| [&id.to_be_bytes()[..], &value.to_be_bytes()].concat());
    assert_eq!(read_frame(&mut far).await, (4, 0, 0, settings.concat()));
    let update = 15_663_105_u32.to_be_bytes().to_vec();
    assert_eq!(read_frame(&mut far).await, (8, 0, 0, update));
}

#[tokio::test]
async fn a_chromium_client_gives_a_window_back_once_about_half_of_it_is_spent() {
    let (near, mut far) = duplex(1 << 20);
    let (mut sender, conn) = handshake_split(&chromium_builder(0, None), Box::new(near))
        .await
        .unwrap();
    tokio::spawn(conn);
    far.write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0]).await.unwrap();
    far.write_all(&[0, 0, 0, 4, 1, 0, 0, 0, 0]).await.unwrap();
    far.read_exact(&mut [0; 24]).await.unwrap();
    let mut request = http::Request::get("https://example.com/a")
        .body(())
        .unwrap();
    request.extensions_mut().insert(h2::ext::AuthorityFirst);
    let (response, _) = sender.send_request(request, true).unwrap();
    let headers = loop {
        let frame = read_frame(&mut far).await;
        if frame.0 == 1 {
            break frame.3;
        }
    };
    // `:method: GET`, then `:authority` as a literal to index, which comes ahead of `:scheme`.
    assert_eq!(headers[..2], [0x82, 0x41]);

    far.write_all(&[0, 0, 1, 1, 4, 0, 0, 0, 1, 0x88])
        .await
        .unwrap();
    let body = response.await.unwrap().into_body();
    let reader = tokio::spawn(drain(body));
    let hold = WINDOW / 2 - WINDOW / 64;
    write_data(&mut far, hold - 1).await;
    far.write_all(&[0, 0, 8, 6, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8])
        .await
        .unwrap();
    loop {
        let (kind, _, stream, _) = read_frame(&mut far).await;
        assert!(kind != 8 || stream == 0, "an early WINDOW_UPDATE");
        if kind == 6 {
            break;
        }
    }
    write_data(&mut far, 1).await;
    let update = loop {
        let frame = read_frame(&mut far).await;
        if frame.0 == 8 {
            break frame;
        }
    };
    assert_eq!(update.2, 1);
    assert_eq!(update.3, u32::try_from(hold).unwrap().to_be_bytes());
    reader.abort();
}

#[tokio::test]
async fn streams_nobody_reads_do_not_stop_the_others_on_a_chromium_connection() {
    one_stream_reads_past_others(4, None).await;
}

#[tokio::test]
async fn streams_nobody_reads_leave_a_limited_connection_the_rest_of_its_window() {
    let limit = H2WindowLimit::new(1 << 20, 4 << 20);
    one_stream_reads_past_others(3, limit).await;
}

async fn one_stream_reads_past_others(others: usize, limit: Option<H2WindowLimit>) {
    let (near, far) = duplex(1 << 20);
    tokio::spawn(async move {
        let mut conn = h2::server::handshake(far).await.unwrap();
        while let Some(Ok((_, mut respond))) = conn.accept().await {
            let mut send = respond
                .send_response(http::Response::new(()), false)
                .unwrap();
            send.send_data(Bytes::from(vec![0; 2 * WINDOW]), true)
                .unwrap();
        }
    });
    let (mut sender, conn) = handshake_split(&chromium_builder(0, limit), Box::new(near))
        .await
        .unwrap();
    tokio::spawn(conn);
    let mut get = async || {
        let request = http::Request::get("https://example.com/").body(()).unwrap();
        let (response, _) = sender.send_request(request, true).unwrap();
        response.await.unwrap().into_body()
    };
    let mut unread = Vec::new();
    for _ in 0..others {
        unread.push(get().await);
    }
    let patience = Duration::from_secs(10);
    let read = tokio::time::timeout(patience, async { drain(get().await).await });
    assert_eq!(read.await.unwrap(), 2 * WINDOW);
}
