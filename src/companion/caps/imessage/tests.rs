use super::{chat_db::typed_stream_text, *};
use crate::companion::caps::testing::{Bed, FakeJob, until};
use rusqlite::{Connection, params};

const SCHEMA: &str = "
    CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT);
    CREATE TABLE chat (ROWID INTEGER PRIMARY KEY, guid TEXT, chat_identifier TEXT, style INTEGER,
        account_login TEXT, last_addressed_handle TEXT);
    CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
    CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
    CREATE TABLE message (ROWID INTEGER PRIMARY KEY, guid TEXT, text TEXT, attributedBody BLOB, handle_id INTEGER,
        service TEXT, date INTEGER, is_from_me INTEGER, associated_message_type INTEGER, item_type INTEGER,
        destination_caller_id TEXT);
    INSERT INTO handle VALUES (1, '+15550100'), (2, 'other@example.com'), (3, 'me@example.com');
    INSERT INTO chat VALUES (1, 'iMessage;-;+15550100', '+15550100', 45, 'E:me@example.com', 'me@example.com'),
        (2, 'iMessage;+;chat9', 'chat9', 43, 'E:me@example.com', NULL),
        (3, 'iMessage;-;me@example.com', 'me@example.com', 45, 'E:me@example.com', NULL);
    INSERT INTO chat_handle_join VALUES (1, 1), (2, 1), (2, 2), (3, 3);";

struct Mac {
    bed: Bed,
    cap: Arc<IMessage>,
    db: Connection,
    ctx: Ctx,
}

/// A message row with the usual values.
struct Row<'a> {
    chat: i64,
    handle: i64,
    text: Option<&'a str>,
    from_me: bool,
}

const TEXT: Row = Row { chat: 1, handle: 1, text: Some("hi"), from_me: false };

impl Mac {
    fn new() -> Self {
        let bed = Bed::new();
        std::fs::create_dir_all(bed.path("Library/Messages")).unwrap();
        let db = Connection::open(bed.path("Library/Messages/chat.db")).unwrap();
        db.execute_batch(SCHEMA).unwrap();
        let script = bed.program(
            "osascript",
            "#!/bin/sh\nprintf '%s|' \"$3\" \"$4\" \"$5\" >> \"$HOME/sent\"\n\
             case \"$5\" in *deny*) echo 'secret: not allowed (-1743)' >&2; exit 1;; *fail*) echo secret >&2; exit 1;; esac\n",
        );
        let cap = Arc::new(IMessage::new(bed.env(&[]), script, true));
        let ctx = bed.ctx(Value::Null);
        Self { bed, cap, db, ctx }
    }

    fn add(&self, row: Row) -> i64 {
        self.db
            .execute(
                "INSERT INTO message (guid, text, handle_id, service, date, is_from_me) VALUES ('g', ?1, ?2, 'iMessage', 700000000, ?3)",
                params![row.text, row.handle, row.from_me],
            )
            .unwrap();
        let id = self.db.last_insert_rowid();
        self.db.execute("INSERT INTO chat_message_join VALUES (?1, ?2)", (row.chat, id)).unwrap();
        id
    }

    fn change(&self, id: i64, set: &str) {
        self.db.execute(&format!("UPDATE message SET {set} WHERE ROWID = ?1"), [id]).unwrap();
    }

    async fn invoke(&self, action: &str, args: Value) -> Result<Value> {
        self.cap.invoke(&self.ctx, action, args).await
    }

    /// All frames of a one second watch.
    async fn watch(&self, after: i64, handles: Value) -> (Vec<Value>, Value) {
        let job = FakeJob::default();
        let args = json!({"after": after, "handles": handles, "max_s": 1});
        let result = self.cap.invoke_job(&self.ctx, &job, "watch", args).await.unwrap();
        (job.frames.into_inner().unwrap(), result)
    }
}

/// An archived attributed string as Messages writes it.
fn archived(text: &str) -> Vec<u8> {
    let mut blob = b"\x04\x0bstreamtyped\x81\xe8\x03\x84\x01@\x84\x84\x84\x12NSAttributedString\0\x84\x84\x08NSObject\0\x85\x92\x84\x84\x84\x08NSString\x01\x94\x84\x01+".to_vec();
    match u8::try_from(text.len()).ok().filter(|n| *n < 0x80) {
        Some(n) => blob.push(n),
        None => {
            blob.push(0x81);
            blob.extend(u16::try_from(text.len()).unwrap().to_le_bytes());
        }
    }
    blob.extend(text.as_bytes());
    blob.extend(b"\x86\x84\x02iI\x01\x05");
    blob
}

#[tokio::test]
async fn only_plain_messages_of_the_handles_arrive() {
    let mac = Mac::new();
    let old = mac.add(TEXT);
    let first = mac.add(TEXT);
    let reaction = mac.add(TEXT);
    mac.change(reaction, "associated_message_type = 2000");
    mac.add(Row { chat: 2, ..TEXT });
    mac.add(Row { handle: 2, ..TEXT });
    mac.add(Row { text: Some("\u{fffc}"), ..TEXT });
    mac.add(Row { from_me: true, ..TEXT });
    let other_service = mac.add(TEXT);
    mac.change(other_service, "service = 'RCS'");
    let archive = mac.add(Row { text: None, ..TEXT });
    let long = "é".repeat(100);
    mac.db.execute("UPDATE message SET attributedBody = ?1 WHERE ROWID = ?2", (archived(&long), archive)).unwrap();
    mac.change(archive, "date = 700000000000000000, service = 'SMS'");
    let last = mac.add(Row { handle: 2, ..TEXT });

    let (frames, result) = mac.watch(old, json!([" +1 (555) 0100 "])).await;
    assert_eq!(frames[0], json!({"cursor": old}));
    assert_eq!(
        frames[1],
        json!({"rowid": first, "guid": "g", "handle": "+15550100", "chat_guid": "iMessage;-;+15550100", "text": "hi",
            "date_unix": 1678307200, "from_me": false, "service": "iMessage"})
    );
    assert_eq!(frames[2]["text"], *long);
    assert_eq!((&frames[2]["date_unix"], &frames[2]["service"]), (&json!(1678307200), &json!("SMS")));
    assert_eq!(frames.len(), 3);
    assert_eq!(result, json!({"cursor": last}), "the cursor moves past ignored rows");
}

#[tokio::test]
async fn a_watch_starts_at_the_newest_row_and_ends_with_the_next_one() {
    let mac = Mac::new();
    let old = mac.add(TEXT);
    let job = Arc::new(FakeJob::default());
    let (cap, ctx, first) = (mac.cap.clone(), mac.ctx.clone(), job.clone());
    let args = json!({"after": 0, "handles": ["+15550100"], "max_s": 840});
    let running = tokio::spawn(async move { cap.invoke_job(&ctx, &*first, "watch", args).await });
    until(|| job.frames.lock().unwrap().len() == 1).await;
    assert_eq!(job.frames.lock().unwrap()[0], json!({"cursor": old}));
    let new = mac.add(TEXT);
    until(|| job.frames.lock().unwrap().len() == 2).await;
    mac.watch(0, json!(["+15550100"])).await;
    assert_eq!(running.await.unwrap().unwrap(), json!({"cursor": new}));
    assert!(
        mac.invoke("watch", json!({"after": 0, "handles": ["+15550100"], "max_s": 1})).await.is_err(),
        "no progress"
    );
}

#[tokio::test]
async fn own_messages_count_only_in_a_chat_with_oneself() {
    let mac = Mac::new();
    let start = mac.add(TEXT);
    let sent = mac.invoke("send", json!({"handle": "ME@example.com", "text": "-- \"; reply"})).await.unwrap();
    assert_eq!(sent, json!({"sent": true}));
    assert_eq!(mac.bed.read("sent"), "--|me@example.com|-- \"; reply|");
    let own = |text, from_me| Row { chat: 3, handle: 3, text: Some(text), from_me };
    mac.add(own("-- \"; reply", true));
    mac.add(own("-- \"; reply", false));
    mac.add(own("note", true));
    mac.add(own("note", false));
    let (frames, _) = mac.watch(start, json!(["me@example.com"])).await;
    assert_eq!(frames.len(), 2);
    assert_eq!((&frames[1]["text"], &frames[1]["from_me"]), (&json!("note"), &json!(true)));
}

#[tokio::test]
async fn failures_name_the_permission_and_nothing_else() {
    let mac = Mac::new();
    let send = |text: &str| mac.invoke("send", json!({"handle": "+15550100", "text": text}));
    let denied = send("deny").await.unwrap_err().message;
    assert!(denied.contains("Automation") && !denied.contains("secret"));
    assert_eq!(send("fail").await.unwrap_err().message, "Messages could not send the reply.");
    assert!(send(&"x".repeat(8001)).await.is_err());
    assert!(mac.invoke("send", json!({"handle": "12", "text": "x"})).await.is_err());
    assert_eq!(
        mac.invoke("status", json!({})).await.unwrap(),
        json!({"ready": true, "cursor": 0, "accounts": ["me@example.com"]})
    );
    assert_eq!(mac.cap.unavailable(&mac.ctx).await, None);
    std::fs::remove_file(mac.bed.path("Library/Messages/chat.db")).unwrap();
    let status = mac.invoke("status", json!({})).await.unwrap();
    assert!(status["ready"] == false && status["reason"].as_str().unwrap().contains("Full Disk Access"));
    assert!(mac.cap.unavailable(&mac.ctx).await.is_some() && mac.cap.manifest(&mac.ctx).await.is_some());
    let elsewhere = IMessage::new(mac.bed.env(&[]), "/x".into(), false);
    assert!(elsewhere.manifest(&mac.ctx).await.is_none() && elsewhere.unavailable(&mac.ctx).await.is_some());
}

#[test]
fn handles_and_archives() {
    assert_eq!(normal_handle("1-555-010-0000").as_deref(), Some("+15550100000"));
    assert_eq!(normal_handle(" Me@Example.com").as_deref(), Some("me@example.com"));
    for bad in ["", "123456", "+1234567890123456", "a@b", "tel:+15550100"] {
        assert_eq!(normal_handle(bad), None, "{bad}");
    }
    assert_eq!(typed_stream_text(&archived("short")).as_deref(), Some("short"));
    let mut cut = archived("short");
    cut.truncate(cut.len() - 12);
    assert_eq!(typed_stream_text(&cut), None);
    assert_eq!(typed_stream_text(b"NSString"), None);
}
