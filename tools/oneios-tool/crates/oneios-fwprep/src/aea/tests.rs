// SPDX-License-Identifier: GPL-3.0-or-later

use super::decrypt::*;
use super::*;
use crate::readat::ReadAt;
use crate::util::testutil::TempDir;
use flate2::write::ZlibEncoder;
use hkdf::Hkdf;
use hmac::{Hmac as HmacImpl, Mac};
use sha2::{Digest, Sha256};
use std::io::{self, BufRead, BufReader, Cursor, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

fn spawn_http_server<F>(handler: F) -> (SocketAddr, thread::JoinHandle<()>)
where
    F: Fn(usize) -> (u16, &'static str, &'static [u8]) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let mut req_no = 0usize;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut line = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let _ = reader.read_line(&mut line);
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if line == "\r\n" || line == "\n" => break,
                    Ok(_) => {}
                }
            }
            req_no += 1;
            let (status, reason, body) = handler(req_no);
            let resp =
                format!("HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.flush();
            if status == 200 || status == 404 {
                break;
            }
        }
    });
    (addr, handle)
}

#[test]
fn get_private_key_falls_back_to_ipv4_after_reset() {
    let (ok_addr, ok_srv) = spawn_http_server(|_| (200, "OK", b"pem-key-data"));
    let reset_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let reset_addr = reset_listener.local_addr().unwrap();
    let reset_srv = thread::spawn(move || {
        if let Ok((stream, _)) = reset_listener.accept() {
            drop(stream);
        }
    });

    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_cb = Arc::clone(&seen);
    let resolve: &'static (dyn Fn(&str, &str, u16) -> io::Result<Vec<SocketAddr>> + Sync) =
        Box::leak(Box::new(move |network: &str, _host: &str, _port: u16| {
            seen_cb.lock().unwrap().push(network.to_string());
            if network == "tcp" {
                Ok(vec![reset_addr])
            } else {
                Ok(vec![ok_addr])
            }
        }));
    let dial = FcsDial { resolve, retry_delay: Duration::ZERO };

    let url = format!("http://{ok_addr}/key");
    let mut md = Metadata::default();
    md.0.insert(KEY_URL.to_string(), url.as_bytes().to_vec());
    let got = md.get_private_key(None, &dial).unwrap();
    assert_eq!(got, vec![(url, b"pem-key-data".to_vec())]);
    assert_eq!(*seen.lock().unwrap(), vec!["tcp", "tcp4"]);
    ok_srv.join().unwrap();
    reset_srv.join().unwrap();
}

#[test]
fn get_private_key_retries_dual_stack_on_ipv6_only_transient_failure() {
    let (ok_addr, ok_srv) = spawn_http_server(|_| (200, "OK", b"ipv6-only-key"));
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let seen_cb = Arc::clone(&seen);
    let calls_cb = Arc::clone(&calls);
    let resolve: &'static (dyn Fn(&str, &str, u16) -> io::Result<Vec<SocketAddr>> + Sync) =
        Box::leak(Box::new(move |network: &str, _host: &str, _port: u16| {
            let n = calls_cb.fetch_add(1, Ordering::SeqCst) + 1;
            seen_cb.lock().unwrap().push(network.to_string());
            if n == 1 {
                return Err(io::Error::other("temporary reset"));
            }
            if network == "tcp4" {
                return Err(io::Error::other("network is unreachable"));
            }
            Ok(vec![ok_addr])
        }));
    let dial = FcsDial { resolve, retry_delay: Duration::ZERO };

    let url = format!("http://{ok_addr}/key");
    let mut md = Metadata::default();
    md.0.insert(KEY_URL.to_string(), url.as_bytes().to_vec());
    let got = md.get_private_key(None, &dial).unwrap();
    assert_eq!(got, vec![(url, b"ipv6-only-key".to_vec())]);
    assert_eq!(*seen.lock().unwrap(), vec!["tcp", "tcp4", "tcp"]);
    ok_srv.join().unwrap();
}

#[test]
fn get_private_key_does_not_retry_on_404() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let (addr, srv) = spawn_http_server(move |_| {
        hits_srv.fetch_add(1, Ordering::SeqCst);
        (404, "Not Found", b"not found")
    });
    let dial = FcsDial { resolve: &system_resolve, retry_delay: Duration::ZERO };
    let url = format!("http://{addr}/missing");
    let mut md = Metadata::default();
    md.0.insert(KEY_URL.to_string(), url.as_bytes().to_vec());
    assert!(md.get_private_key(None, &dial).is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    srv.join().unwrap();
}

#[test]
fn get_private_key_retries_on_5xx() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let (addr, srv) = spawn_http_server(move |_| {
        if hits_srv.fetch_add(1, Ordering::SeqCst) == 0 {
            (503, "Service Unavailable", b"unavailable")
        } else {
            (200, "OK", b"recovered-key")
        }
    });
    let dial = FcsDial { resolve: &system_resolve, retry_delay: Duration::ZERO };
    let url = format!("http://{addr}/retry");
    let mut md = Metadata::default();
    md.0.insert(KEY_URL.to_string(), url.as_bytes().to_vec());
    let got = md.get_private_key(None, &dial).unwrap();
    assert_eq!(got, vec![(url, b"recovered-key".to_vec())]);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    srv.join().unwrap();
}

fn make_segment_job(cluster: u32, index: u32, plain: &[u8], compressed: &[u8]) -> (DecryptSegment, Vec<u8>) {
    let cluster_prk = Arc::new([0x42u8; 32]);
    let mut key_info = Vec::new();
    key_info.extend_from_slice(SEGMENT_KEY_INFO);
    key_info.extend_from_slice(&index.to_le_bytes());
    let prk = Hkdf::<Sha256>::from_prk(&cluster_prk[..]).unwrap();
    let key = expand_header_key(&prk, &key_info).unwrap();
    let encrypted = crypt_ctr(compressed, &key.key, &key.iv).unwrap();
    let mac = get_hmac(&key.mac, &encrypted, &[]);
    let checksum: [u8; 32] = Sha256::digest(plain).into();
    let job = DecryptSegment {
        cluster,
        index,
        header: SegmentHeader {
            decompressed_size: plain.len() as u32,
            compressed_size: compressed.len() as u32,
            checksum,
        },
        mac,
        cluster_prk,
        input: 0,
        output: 0,
    };
    (job, encrypted)
}

#[test]
fn decrypt_segment_lzvn() {
    let plain = b"iDroid AEA LZVN segment\n".repeat(128);
    let mut framed = Vec::new();
    lzfse_rust::encode_bytes(&plain, &mut framed).unwrap();
    assert_eq!(&framed[..4], b"bvxn", "expected LZVN bvxn block for 3 KiB input");
    let payload_len = u32::from_le_bytes(framed[8..12].try_into().unwrap()) as usize;
    let compressed = &framed[12..12 + payload_len];
    assert!(compressed.len() < plain.len());

    let (base_job, encrypted) = make_segment_job(1, 2, &plain, compressed);
    let cases = [
        ("valid", Compression::LZVN, plain.len(), None),
        ("short output", Compression::LZVN, plain.len() + 1, Some("invalid LZVN segment")),
        ("overlong output", Compression::LZVN, plain.len() - 1, Some("invalid LZVN segment")),
        ("LZ4 is unsupported", Compression::LZ4, plain.len(), Some("unsupported compression type: LZ4")),
    ];
    for (name, compression, size, want_err) in cases {
        let mut job = base_job.clone();
        job.header.decompressed_size = size as u32;
        let mut decoder = SegmentDecoder::default();
        let res = decoder.decrypt(&encrypted, &job, compression, CHECKSUM_SHA256);
        match want_err {
            Some(substr) => {
                let err = res.expect_err(name).to_string();
                assert!(err.contains(substr), "{name}: got {err:?}, want {substr:?}");
            }
            None => {
                let got = res.expect(name);
                assert_eq!(got, plain.as_slice(), "{name}");
            }
        }
    }
}

#[test]
fn decrypt_segment_lzma() {
    let plain = b"iDroid AEA LZMA segment\n".repeat(64);
    let mut compressed = Vec::new();
    lzma_rs::xz_compress(&mut Cursor::new(&plain), &mut compressed).unwrap();
    let (job, encrypted) = make_segment_job(1, 3, &plain, &compressed);
    let mut decoder = SegmentDecoder::default();
    let got = decoder.decrypt(&encrypted, &job, Compression::LZMA, CHECKSUM_SHA256).unwrap();
    assert_eq!(got, plain.as_slice());

    // Overlong expected size check (claimed smaller than actual)
    let mut bad = job.clone();
    bad.header.decompressed_size = (plain.len() - 1) as u32;
    let err = decoder.decrypt(&encrypted, &bad, Compression::LZMA, CHECKSUM_SHA256).unwrap_err();
    assert!(err.to_string().contains("invalid LZMA segment"));
}

#[test]
fn decrypt_segment_zlib_and_lzfse() {
    let plain = b"iDroid AEA zlib/lzfse segment payload 0123456789\n".repeat(200);
    // ZLIB
    let mut enc = ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(&plain).unwrap();
    let zbytes = enc.finish().unwrap();
    let (zjob, zenc) = make_segment_job(0, 0, &plain, &zbytes);
    let mut decoder = SegmentDecoder::default();
    assert_eq!(decoder.decrypt(&zenc, &zjob, Compression::ZLIB, CHECKSUM_SHA256).unwrap(), plain.as_slice());

    // LZFSE (large enough to use bvx2 FSE block)
    let mut lbytes = Vec::new();
    lzfse_rust::encode_bytes(&plain, &mut lbytes).unwrap();
    let (ljob, lenc) = make_segment_job(0, 1, &plain, &lbytes);
    assert_eq!(decoder.decrypt(&lenc, &ljob, Compression::LZFSE, CHECKSUM_SHA256).unwrap(), plain.as_slice());
}

/// Build a valid AEA1 symmetric archive for end-to-end tests.
fn build_aea_archive(
    plain: &[u8],
    key: &[u8; 32],
    segment_size: u32,
    segments_per_cluster: u32,
    compression: Compression,
    checksum: u8,
    padding: &[u8],
) -> Vec<u8> {
    let profile_word: u32 = PROFILE_SYMMETRIC_ENCRYPTION;
    let main_salt = [0x11u8; 32];

    // Auth data: one entry `encryption_key\0<hex>`
    let key_hex = crate::util::hex(key);
    let mut kv = Vec::new();
    kv.extend_from_slice(b"encryption_key\0");
    kv.extend_from_slice(key_hex.as_bytes());
    let mut auth = Vec::new();
    auth.extend_from_slice(&((kv.len() + 4) as u32).to_le_bytes());
    auth.extend_from_slice(&kv);

    let mut main_info = Vec::new();
    main_info.extend_from_slice(MAIN_KEY_INFO);
    main_info.extend_from_slice(&profile_word.to_le_bytes());
    let main_key = derive_key(key, &main_salt, &main_info).unwrap();

    // Padding MAC
    let mut next_mac: Hmac = [0u8; 32];
    if !padding.is_empty() {
        let hk = Hkdf::<Sha256>::new(None, &main_key);
        let pkey = expand_header_key(&hk, PADDING_KEY_INFO).unwrap();
        let mut mac = HmacImpl::<Sha256>::new_from_slice(&pkey.mac).unwrap();
        mac.update(padding);
        next_mac = mac.finalize().into_bytes().into();
    }

    let csum_bytes = checksum_size(checksum).unwrap() as usize;
    let entry_size = 8 + csum_bytes;
    let spc = segments_per_cluster as usize;
    let cluster_plain_size = segment_size as usize * spc;
    let num_clusters = if plain.is_empty() { 0 } else { (plain.len() - 1) / cluster_plain_size + 1 };

    // Build clusters in reverse so each cluster header carries the next cluster's HMAC.
    let mut cluster_blobs: Vec<Vec<u8>> = Vec::with_capacity(num_clusters);
    for c in (0..num_clusters).rev() {
        let (cluster_key, material) = cluster_key_material(&main_key, c as u32).unwrap();
        let (prk_ga, _) = Hkdf::<Sha256>::extract(None, &cluster_key);
        let prk = Hkdf::<Sha256>::from_prk(&prk_ga[..]).unwrap();

        let mut seg_headers = vec![0u8; entry_size * spc];
        let mut macs = vec![0u8; 32 + 32 * spc];
        macs[..32].copy_from_slice(&next_mac);
        let mut seg_payloads = Vec::new();

        for i in 0..spc {
            let start = c * cluster_plain_size + i * segment_size as usize;
            if start >= plain.len() {
                continue;
            }
            let end = (start + segment_size as usize).min(plain.len());
            let chunk = &plain[start..end];
            let packed = match compression {
                Compression::NONE => chunk.to_vec(),
                Compression::ZLIB => {
                    let mut e = ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                    e.write_all(chunk).unwrap();
                    let out = e.finish().unwrap();
                    if out.len() < chunk.len() {
                        out
                    } else {
                        chunk.to_vec()
                    }
                }
                Compression::LZFSE => {
                    let mut out = Vec::new();
                    lzfse_rust::encode_bytes(chunk, &mut out).unwrap();
                    if out.len() < chunk.len() {
                        out
                    } else {
                        chunk.to_vec()
                    }
                }
                _ => panic!("unsupported test compression"),
            };

            let mut sinfo = Vec::new();
            sinfo.extend_from_slice(SEGMENT_KEY_INFO);
            sinfo.extend_from_slice(&(i as u32).to_le_bytes());
            let skey = expand_header_key(&prk, &sinfo).unwrap();
            let enc = crypt_ctr(&packed, &skey.key, &skey.iv).unwrap();
            let smac = get_hmac(&skey.mac, &enc, &[]);
            macs[32 + 32 * i..32 + 32 * (i + 1)].copy_from_slice(&smac);

            let entry = &mut seg_headers[i * entry_size..(i + 1) * entry_size];
            entry[0..4].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
            entry[4..8].copy_from_slice(&(enc.len() as u32).to_le_bytes());
            match checksum {
                CHECKSUM_SHA256 => {
                    let sum: [u8; 32] = Sha256::digest(chunk).into();
                    entry[8..40].copy_from_slice(&sum);
                }
                CHECKSUM_MURMUR => {
                    let sum = murmur64(chunk);
                    entry[8..16].copy_from_slice(&sum.to_le_bytes());
                }
                _ => {}
            }
            seg_payloads.extend_from_slice(&enc);
        }

        decrypt_ctr_in_place(&mut seg_headers, &material.key, &material.iv).unwrap();
        next_mac = get_hmac(&material.mac, &seg_headers, &macs);
        let mut blob = Vec::with_capacity(seg_headers.len() + macs.len() + seg_payloads.len());
        blob.extend_from_slice(&seg_headers);
        blob.extend_from_slice(&macs);
        blob.extend_from_slice(&seg_payloads);
        cluster_blobs.push(blob);
    }
    cluster_blobs.reverse();

    let total_clusters_len: usize = cluster_blobs.iter().map(|b| b.len()).sum();
    let encrypted_size = (12 + auth.len() + 32 + 112 + total_clusters_len + padding.len()) as u64;

    let mut root_plain = [0u8; 48];
    root_plain[0..8].copy_from_slice(&(plain.len() as u64).to_le_bytes());
    root_plain[8..16].copy_from_slice(&encrypted_size.to_le_bytes());
    root_plain[16..20].copy_from_slice(&segment_size.to_le_bytes());
    root_plain[20..24].copy_from_slice(&segments_per_cluster.to_le_bytes());
    root_plain[24] = compression.0;
    root_plain[25] = checksum;

    let root_hk = Hkdf::<Sha256>::new(None, &main_key);
    let rkey = expand_header_key(&root_hk, ROOT_HEADER_ENCRYPTED_KEY_INFO).unwrap();
    let enc_root_data = crypt_ctr(&root_plain, &rkey.key, &rkey.iv).unwrap();
    let mut salt = Vec::with_capacity(32 + auth.len());
    salt.extend_from_slice(&next_mac);
    salt.extend_from_slice(&auth);
    let root_mac = get_hmac(&rkey.mac, &enc_root_data, &salt);

    let mut archive = Vec::with_capacity(encrypted_size as usize);
    archive.extend_from_slice(MAGIC);
    archive.extend_from_slice(&profile_word.to_le_bytes());
    archive.extend_from_slice(&(auth.len() as u32).to_le_bytes());
    archive.extend_from_slice(&auth);
    archive.extend_from_slice(&main_salt);
    archive.extend_from_slice(&root_mac);
    archive.extend_from_slice(&enc_root_data);
    archive.extend_from_slice(&next_mac);
    for blob in cluster_blobs {
        archive.extend_from_slice(&blob);
    }
    archive.extend_from_slice(padding);
    assert_eq!(archive.len() as u64, encrypted_size);
    archive
}

#[test]
fn decrypt_file_and_reader_round_trip() {
    let mut plain = Vec::new();
    for i in 0u32..4000 {
        plain.extend_from_slice(format!("line-{i:04}: the quick brown fox jumps over the lazy dog\n").as_bytes());
    }
    let key = [0xABu8; 32];
    let archive = build_aea_archive(&plain, &key, 4096, 3, Compression::ZLIB, CHECKSUM_SHA256, b"pad-bytes-1234");

    // Metadata + embedded hex symmetric key
    let md = read_metadata(&archive, archive.len() as u64).unwrap();
    let resolved_key = md.symmetric_key(None, &DEFAULT_DIAL).unwrap();
    assert_eq!(resolved_key, key);

    // Full file decryption (multi-threaded)
    let dir = TempDir::new();
    let in_path = dir.join("in.aea");
    let out_path = dir.join("out.bin");
    std::fs::write(&in_path, &archive).unwrap();
    decrypt_file(in_path.to_str().unwrap(), out_path.to_str().unwrap(), &resolved_key).unwrap();
    assert_eq!(std::fs::read(&out_path).unwrap(), plain);

    // Tampered padding must fail decrypt_file
    let mut bad_pad = archive.clone();
    *bad_pad.last_mut().unwrap() ^= 1;
    let bad_path = dir.join("badpad.aea");
    std::fs::write(&bad_path, &bad_pad).unwrap();
    let err =
        decrypt_file(bad_path.to_str().unwrap(), dir.join("bad.bin").to_str().unwrap(), &resolved_key).unwrap_err();
    assert!(err.to_string().contains("invalid padding HMAC"), "got: {err}");

    // Random-access Reader with tiny cache (2 segments) and concurrent readers
    let reader = Arc::new(Reader::new(Arc::new(archive), bad_pad.len() as u64, &resolved_key, 8192).unwrap());
    assert_eq!(reader.size(), plain.len() as u64);

    // Cross-segment read
    let mut slice = vec![0u8; 6000];
    reader.read_exact_at(&mut slice, 3500).unwrap();
    assert_eq!(slice, &plain[3500..9500]);

    // Read past end -> UnexpectedEof
    let mut tail = [0u8; 16];
    let err = reader.read_exact_at(&mut tail, plain.len() as u64 - 4).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

    // Concurrent readers hitting overlapping and distinct segments
    let plain_arc = Arc::new(plain);
    let mut handles = Vec::new();
    for t in 0..8usize {
        let r = Arc::clone(&reader);
        let p = Arc::clone(&plain_arc);
        handles.push(thread::spawn(move || {
            for step in 0..12usize {
                let off = ((t * 7919 + step * 3571) % (p.len() - 512)) as u64;
                let mut buf = [0u8; 512];
                r.read_exact_at(&mut buf, off).unwrap();
                assert_eq!(&buf[..], &p[off as usize..off as usize + 512]);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
}

#[test]
fn decrypt_archive_murmur_and_lzfse() {
    let plain = b"Murmur64 + LZFSE archive check!\n".repeat(500);
    let key = [0x5Cu8; 32];
    let archive = build_aea_archive(&plain, &key, 4096, 2, Compression::LZFSE, CHECKSUM_MURMUR, b"");
    let reader = Reader::new(Arc::new(archive.clone()), archive.len() as u64, &key, 0).unwrap();
    let mut got = vec![0u8; plain.len()];
    reader.read_exact_at(&mut got, 0).unwrap();
    assert_eq!(got, plain);
}

/// A one-segment cache forces reuse between stored and compressed segments.
/// Include a short final segment to exercise changes of buffer size.
fn test_reader() -> (Reader, Vec<u8>) {
    const SIZE: usize = 4096;
    let mut archive = Vec::new();
    let mut plain = Vec::new();
    let mut segments = Vec::new();
    for (i, length) in [SIZE, SIZE, SIZE, 127].into_iter().enumerate() {
        let data = vec![(i + 1) as u8; length];
        let payload = if i % 2 != 0 {
            let mut enc = ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(&data).unwrap();
            enc.finish().unwrap()
        } else {
            data.clone()
        };
        let cluster_prk = Arc::new([0x42u8; 32]);
        let mut info = Vec::new();
        info.extend_from_slice(SEGMENT_KEY_INFO);
        info.extend_from_slice(&(i as u32).to_le_bytes());
        let prk = Hkdf::<Sha256>::from_prk(&cluster_prk[..]).unwrap();
        let key = expand_header_key(&prk, &info).unwrap();
        let ciphertext = crypt_ctr(&payload, &key.key, &key.iv).unwrap();
        let mac = get_hmac(&key.mac, &ciphertext, &[]);
        let checksum: [u8; 32] = Sha256::digest(&data).into();
        let job = DecryptSegment {
            cluster: 0,
            index: i as u32,
            header: SegmentHeader { compressed_size: payload.len() as u32, decompressed_size: length as u32, checksum },
            mac,
            cluster_prk,
            input: archive.len() as u64,
            output: plain.len() as u64,
        };
        segments.push(job);
        archive.extend_from_slice(&ciphertext);
        plain.extend_from_slice(&data);
    }
    let root = RootHeader {
        file_size: plain.len() as u64,
        encrypted_size: archive.len() as u64,
        segment_size: SIZE as u32,
        segments_per_cluster: 4,
        compression: Compression::ZLIB,
        checksum: CHECKSUM_SHA256,
    };
    let reader = Reader::from_parts_for_test(Arc::new(archive), root, segments, 1);
    (reader, plain)
}

#[test]
fn test_reader_eviction() {
    let (r, want) = test_reader();
    let held = r.segment(0).unwrap();
    let r = Arc::new(r);
    let want = Arc::new(want);
    let mut handles = Vec::new();
    for i in 0..8usize {
        let r = Arc::clone(&r);
        let want = Arc::clone(&want);
        handles.push(thread::spawn(move || {
            let mut dst = vec![0u8; want.len() + 1];
            for j in 0..16usize {
                let off = (i * 997 + j * 1543) % want.len();
                let (n, res) = r.read_at_partial(&mut dst, off as u64);
                let err = res.expect_err("expected EOF");
                assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "read at {off}: got {n} bytes, {err}");
                assert_eq!(&dst[..n], &want[off..], "read at {off}: mismatched bytes");
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(held.as_slice(), &want[..r.root.segment_size as usize], "eviction changed a segment still in use");
}

#[test]
fn test_reader_does_not_cache_errors() {
    let (mut r, want) = test_reader();
    let mut dst = vec![0u8; want.len()];

    r.segments[1].mac[0] ^= 1;
    let (n, res) = r.read_at_partial(&mut dst, 0);
    assert!(res.is_err() && n == r.root.segment_size as usize, "corrupt segment mac: got {n} bytes, {res:?}");
    r.segments[1].mac[0] ^= 1;

    r.segments[1].header.checksum[0] ^= 1;
    let (n, res) = r.read_at_partial(&mut dst, 0);
    assert!(res.is_err() && n == r.root.segment_size as usize, "corrupt segment checksum: got {n} bytes, {res:?}");
    r.segments[1].header.checksum[0] ^= 1;

    let (n, res) = r.read_at_partial(&mut dst, 0);
    assert!(res.is_ok() && n == want.len() && dst == want, "retry: got {n} bytes, {res:?}");
}
