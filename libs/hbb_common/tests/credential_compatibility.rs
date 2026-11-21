//! Frozen legacy wire fixtures over real loopback TCP. These are protocol
//! compatibility tests, not a substitute for testing released desktop binaries.
use hbb_common::{
    credential_auth::{self, HostAuth},
    credentials,
    message_proto::{self, Hash, LoginRequest},
    tcp::FramedStream,
};
use protobuf::{CodedInputStream, CodedOutputStream, Message, UnknownFields};
use sha2::{Digest, Sha256};
use sodiumoxide::{
    base64,
    crypto::{secretbox, sign},
};
use tokio::net::{TcpListener, TcpStream};

const PASSWORD: &str = "Test only 암호 2026!";
const SALT: &str = "oldS01";
const CHALLENGE: &str = "chal01";

// Deliberately independent of the new credential implementation.
fn old_key(password: &str, salt: &str) -> Vec<u8> {
    Sha256::digest([password.as_bytes(), salt.as_bytes()].concat()).to_vec()
}
fn old_response(key: &[u8], challenge: &str) -> Vec<u8> {
    Sha256::digest([key, challenge.as_bytes()].concat()).to_vec()
}
fn field(bytes: &[u8], number: u32) -> Vec<u8> {
    let mut input = CodedInputStream::from_bytes(bytes);
    let mut unknown = UnknownFields::new();
    let mut value = Vec::new();
    while let Some(tag) = input.read_raw_tag_or_eof().unwrap() {
        if tag == (number << 3 | 2) {
            value = input.read_bytes().unwrap();
        } else {
            protobuf::rt::read_unknown_or_skip_group(tag, &mut input, &mut unknown).unwrap();
        }
    }
    value
}
fn wire_fields(values: &[(u32, &[u8])]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut output = CodedOutputStream::vec(&mut bytes);
    for (number, value) in values {
        output.write_bytes(*number, value).unwrap();
    }
    output.flush().unwrap();
    drop(output);
    bytes
}

async fn exchange(new_host: bool, new_client: bool, remembered: bool, wrong: bool, stored: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (pk, sk) = sign::gen_keypair();
    let transport_key = secretbox::gen_key();
    let host_key = transport_key.clone();
    let stored = stored.to_owned();
    let host = tokio::spawn(async move {
        let (socket, address) = listener.accept().await.unwrap();
        let mut stream = FramedStream::from(socket, address);
        stream.set_key(host_key);
        let mut hash = Hash {
            salt: SALT.into(),
            challenge: CHALLENGE.into(),
            ..Default::default()
        };
        let auth = new_host.then(|| HostAuth::new(&mut hash, &sk.0).unwrap());
        if new_host {
            let mut msg = message_proto::Message::new();
            msg.set_hash(hash.clone());
            stream.send(&msg).await.unwrap();
        } else {
            // Frozen old Message.hash(9), Hash.salt(1), Hash.challenge(2).
            stream
                .send_raw(wire_fields(&[(
                    9,
                    &wire_fields(&[(1, SALT.as_bytes()), (2, CHALLENGE.as_bytes())]),
                )]))
                .await
                .unwrap();
        }
        let bytes = stream.next_timeout(5000).await.unwrap().unwrap();
        let valid = if new_host {
            let msg = message_proto::Message::parse_from_bytes(&bytes).unwrap();
            let Some(message_proto::message::Union::LoginRequest(login)) = msg.union else {
                panic!("missing login");
            };
            if login.credential_proof.is_empty() {
                credentials::verify_challenge(&stored, SALT, CHALLENGE, &login.password)
            } else {
                let plain = auth.unwrap().open(&login.credential_proof).unwrap();
                credentials::verify_password(&stored, &plain.0)
            }
        } else {
            let login = field(&bytes, 7);
            field(&login, 2) == old_response(&old_key(PASSWORD, SALT), CHALLENGE)
        };
        assert_eq!(
            valid, !wrong,
            "host={new_host} client={new_client} remembered={remembered}"
        );
    });
    let socket = TcpStream::connect(address).await.unwrap();
    let mut stream = FramedStream::from(socket, address);
    stream.set_key(transport_key);
    let bytes = stream.next_timeout(5000).await.unwrap().unwrap();
    let password = if wrong {
        "wrong test password"
    } else {
        PASSWORD
    };
    // This cache was produced before updating either endpoint.
    let cached = old_key(password, SALT);
    if new_client {
        let msg = message_proto::Message::parse_from_bytes(&bytes).unwrap();
        let Some(message_proto::message::Union::Hash(hash)) = msg.union else {
            panic!("missing hash");
        };
        assert_eq!(hash.salt, SALT);
        let proof = credential_auth::seal(
            if remembered { b"" } else { password.as_bytes() },
            &hash,
            Some(&pk.0),
        )
        .unwrap();
        assert_eq!(proof.is_some(), new_host && !remembered);
        let mut msg = message_proto::Message::new();
        msg.set_login_request(LoginRequest {
            username: "synthetic-host".into(),
            my_id: "synthetic-operator".into(),
            password: old_response(&cached, &hash.challenge).into(),
            credential_proof: proof.unwrap_or_default().into(),
            ..Default::default()
        });
        stream.send(&msg).await.unwrap();
    } else {
        // An old decoder ignores the added public key and signature fields.
        let hash = field(&bytes, 9);
        assert_eq!(field(&hash, 1), SALT.as_bytes());
        let challenge = String::from_utf8(field(&hash, 2)).unwrap();
        let response = old_response(&cached, &challenge);
        let login = wire_fields(&[
            (1, b"synthetic-host"),
            (2, &response),
            (4, b"synthetic-operator"),
        ]);
        stream.send_raw(wire_fields(&[(7, &login)])).await.unwrap();
    }
    host.await.unwrap();
}

#[tokio::test]
async fn old_new_tcp_matrix_preserves_password_salt_and_remembered_credentials() {
    hbb_common::tcp::init_sodium().unwrap();
    let fixed = credentials::create(PASSWORD, SALT).unwrap();
    let encrypted = hbb_common::password_security::encrypt_str_or_original(PASSWORD, "00", 128);
    let registered = credentials::migrate(&encrypted, SALT, true).unwrap();
    for stored in [&fixed, &registered] {
        for new_host in [false, true] {
            for new_client in [false, true] {
                for remembered in [false, true] {
                    for wrong in [false, true] {
                        exchange(new_host, new_client, remembered, wrong, stored).await;
                    }
                }
            }
        }
    }
    println!("32 TCP cases passed: 2 credential kinds x 4 version pairs x typed/remembered x valid/invalid");
}

#[test]
fn old_decoder_ignores_new_login_field_and_legacy_xor_remains_usable() {
    let response = old_response(&old_key(PASSWORD, SALT), CHALLENGE);
    let login = LoginRequest {
        password: response.clone().into(),
        credential_proof: vec![1, 2, 3].into(),
        ..Default::default()
    };
    assert_eq!(field(&login.write_to_bytes().unwrap(), 2), response);
    let password = "old printable password";
    let key = b"MDesk2024SecureKey!@#";
    let encrypted = base64::encode(
        password
            .bytes()
            .enumerate()
            .map(|(i, b)| b ^ key[i % key.len()])
            .collect::<Vec<_>>(),
        base64::Variant::Original,
    );
    let migrated = credentials::migrate(&encrypted, SALT, true).unwrap();
    assert!(credentials::verify_challenge(
        &migrated,
        SALT,
        CHALLENGE,
        &old_response(&old_key(password, SALT), CHALLENGE)
    ));
}
