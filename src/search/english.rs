//! Exact word families for code search. See docs/terminology-sources.md.
use std::collections::HashMap;
use std::sync::LazyLock;

// One family contributes at most one vote. Transliteration is an explicit
// spelling of a known word, never a guess about an unfamiliar identifier.
const FAMILIES: &[&str] = &[
    // Scheduling and asynchronous work.
    "job zadanie jobs zadaniya",
    "task zadacha tasks zadachi",
    "queue ochered queues",
    "enqueue enqueues enqueued enqueuing enqueueing",
    "dequeue dequeues dequeued dequeuing dequeueing",
    "retry povtorit retries retried retrying",
    "attempt popytka attempts attempted attempting",
    "cancel otmenit cancellation canceled cancelled",
    "abort aborts aborted aborting",
    "pause pauses paused pausing",
    "resume resumes resumed resuming",
    "restart perezapusk restarts restarted restarting",
    "start zapusk starts started starting",
    "stop stops stopped stopping",
    "run runs running ran",
    "execute vypolnit executes executed execution",
    "schedule schedules scheduled scheduling",
    "dispatch dispatches dispatched dispatching",
    "spawn spawns spawned spawning",
    "await awaits awaited awaiting",
    "wait waits waited waiting",
    "join joins joined joining",
    "complete completes completed completion completing",
    "finish finishes finished finishing",
    "skip propustit skips skipped skipping",
    "delay delays delayed delaying",
    "expire expires expired expiration expiry",
    "timeout timeouts",
    "token tokens",
    "worker workers",
    "process processes processed processing",
    "thread potok threads",
    "lock locks locked locking",
    "unlock unlocks unlocked unlocking",
    "release releases released releasing",
    "dispose disposes disposed disposing disposal",
    "subscribe subscribes subscribed subscription subscriptions",
    "unsubscribe unsubscribes unsubscribed unsubscribing",
    "publish publishes published publishing",
    "event sobytie events",
    "handler obrabotchik handlers",
    "callback callbacks",
    "delegate delegates",
    "step shag steps",
    "status statuses",
    "state sostoyanie states",
    "result rezultat results",
    "fail fails failed failure failures",
    "error oshibka errors err",
    "exception isklyuchenie exceptions",
    "throw throws thrown throwing threw",
    "crash crashes crashed crashing",
    "limit limits limited limiting",
    "maximum max",
    "minimum min",
    // Requests, routing and messages.
    "request zapros requests req",
    "response otvet responses resp",
    "reply replies replied replying",
    "message soobshchenie messages msg msgs",
    "send otpravit sends sent sending",
    "receive poluchit receives received recv",
    "connect connects connected connection connections",
    "disconnect disconnects disconnected disconnecting",
    "reconnect reconnects reconnected reconnecting",
    "session seans sessions",
    "client klient clients",
    "server servers",
    "address adres addresses addr",
    "protocol protocols",
    "route routes routing routed",
    "redirect redirects redirected redirecting",
    "target targets",
    "source istochnik sources src",
    "destination destinations dest dst",
    "header zagolovok headers hdr",
    "cookie cookies",
    "certificate certificates cert certs",
    "authenticate authenticated authentication authenticating",
    "authorize authorized authorization authorizing",
    "user polzovatel users usr",
    "permission permissions",
    "allow allows allowed allowing",
    "deny denies denied denying",
    "reject rejects rejected rejection rejecting",
    "accept accepts accepted accepting",
    "upload uploads uploaded uploading",
    "download downloads downloaded downloading",
    "stream streams streaming",
    "socket sockets",
    "domain domains",
    // Storage and common operations.
    "save sohranit sokhranit saves saved",
    "store stores stored storing",
    "persist persists persisted persistence persisting",
    "load zagruzit loads loaded loading",
    "restore vosstanovit restores restored restoring",
    "recover recovers recovered recovery recovering",
    "open otkryt opens opened opening",
    "close zakryt closes closed closing",
    "read chitat reads reading",
    "write zapisat writes writing written",
    "create sozdat creates created creating",
    "delete udalit deletes deleted deleting",
    "remove removes removed removing removal",
    "add dobavit adds added adding",
    "insert inserts inserted insertion inserting",
    "append appends appended appending",
    "update obnovit updates updated updating",
    "change izmenit changes changed changing",
    "replace replaces replaced replacing replacement",
    "clear ochistit clears cleared clearing",
    "reset sbros resets resetting",
    "enable enables enabled enabling",
    "disable disables disabled disabling",
    "initialize initializes initialized initialization init",
    "find nayti finds found finding",
    "search poisk searches searched searching",
    "filter filters filtered filtering",
    "sort sorts sorted sorting",
    "merge merges merged merging",
    "copy kopirovat copies copied copying",
    "file fayl files",
    "directory directories dir dirs",
    "path paths",
    "buffer buffers buf",
    "cache kesh caches cached caching",
    "database databases",
    "query queries queried querying",
    "transaction transactions txn",
    "record records",
    "row rows",
    "column columns col cols",
    "index indexes indices indexed indexing",
    "key klyuch keys",
    "value znachenie values val",
    "item element items elements",
    "list spisok lists",
    "dictionary dictionaries dict",
    "array massiv arrays",
    "object obekt objects obj",
    "collection collections",
    "size razmer sizes",
    "length dlina lengths len",
    "count kolichestvo counts counting counted",
    "number nomer numbers num",
    // Parsing, validation and configuration.
    "validate validates validated validation validating",
    "check proverit checks checked checking",
    "compare compares compared comparison comparing",
    "match matches matched matching",
    "parse parses parsed parsing parser",
    "encode encodes encoded encoding encoder",
    "decode decodes decoded decoding decoder",
    "serialize serializes serialized serialization serializer",
    "deserialize deserializes deserialized deserialization deserializer",
    "convert converts converted conversion converter",
    "normalize normalizes normalized normalization normalizing",
    "format formats formatted formatting formatter",
    "string stroka strings str",
    "character characters char chars",
    "byte bytes",
    "prefix prefixes",
    "suffix suffixes",
    "separator separators sep",
    "delimiter delimiters",
    "parameter parametr parameters param params",
    "argument arguments arg args",
    "option options opt opts",
    "configuration nastroiki configurations config cfg",
    "setting settings",
    "environment environments env",
    "variable variables var vars",
    "attribute attributes attr attrs",
    "property properties prop props",
    "command komanda commands cmd",
    "context contexts ctx",
    "identifier identifiers",
    "function funkciya functions func funktsiya",
    "method metod methods",
    "type types",
    "call calls called calling",
    "invoke invokes invoked invoking invocation",
    "return vernut returns returned returning",
    "input vvod inputs",
    "output vyvod outputs",
];

static LOOKUP: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| {
    FAMILIES
        .iter()
        .flat_map(|&family| {
            family
                .split_ascii_whitespace()
                .map(move |name| (name, family))
        })
        .collect()
});

pub(super) fn family(name: &str) -> Option<&'static str> {
    LOOKUP.get(name).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn families_are_disjoint_and_bounded() {
        let mut words = HashSet::new();
        for row in FAMILIES {
            assert!((2..=5).contains(&row.split_ascii_whitespace().count()));
            for word in row.split_ascii_whitespace() {
                assert!(
                    word.len() >= 3 && word.bytes().all(|c| c.is_ascii_lowercase()),
                    "{word}"
                );
                assert!(words.insert(word), "ambiguous spelling {word}");
                assert_eq!(family(word), Some(*row));
            }
        }
    }
}
