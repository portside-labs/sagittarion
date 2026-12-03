//! What the driver knows about commands: which write, which cannot run in the editor, and how their
//! replies are shaped.

/// Whether a command (upper-cased name, upper-cased arguments) is known to write. `None`: unknown, ask the
/// server (`COMMAND INFO`).
pub fn writes(name: &str, args: &[String]) -> Option<bool> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let has = |w: &str| args.iter().any(|a| a == w);
    if WRITE.binary_search(&name).is_ok() {
        return Some(true);
    }
    if READ.binary_search(&name).is_ok() {
        return Some(false);
    }
    Some(match name {
        "SORT" => has("STORE"),
        "GEORADIUS" | "GEORADIUSBYMEMBER" => has("STORE") || has("STOREDIST"),
        "BITFIELD" => has("SET") || has("INCRBY"),
        "CONFIG" => !matches!(sub, "GET" | "HELP"),
        "CLIENT" => matches!(sub, "KILL" | "PAUSE" | "UNPAUSE"),
        "SCRIPT" => matches!(sub, "FLUSH" | "LOAD"),
        "FUNCTION" => matches!(sub, "LOAD" | "DELETE" | "FLUSH" | "RESTORE"),
        "ACL" => matches!(sub, "SETUSER" | "DELUSER" | "SAVE" | "LOAD"),
        "MODULE" => matches!(sub, "LOAD" | "LOADEX" | "UNLOAD"),
        "CLUSTER" => !matches!(
            sub,
            "INFO"
                | "NODES"
                | "SLOTS"
                | "SHARDS"
                | "MYID"
                | "MYSHARDID"
                | "KEYSLOT"
                | "COUNTKEYSINSLOT"
                | "GETKEYSINSLOT"
                | "LINKS"
                | "REPLICAS"
                | "SLAVES"
                | "COUNT-FAILURE-REPORTS"
                | "HELP"
        ),
        "SLOWLOG" | "LATENCY" => sub == "RESET",
        "MEMORY" => sub == "PURGE",
        "XGROUP" => sub != "HELP",
        "OBJECT" | "XINFO" | "COMMAND" | "PUBSUB" => false,
        _ => return None,
    })
}

/// A reason the editor refuses to run the command, whatever the connection's mode.
pub fn refused(name: &str, args: &[String]) -> Option<&'static str> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    match name {
        "SUBSCRIBE" | "PSUBSCRIBE" | "SSUBSCRIBE" | "UNSUBSCRIBE" | "PUNSUBSCRIBE" | "SUNSUBSCRIBE" => {
            Some("Pub/sub subscriptions are not supported in the query editor (PUBLISH is)")
        }
        "MONITOR" => Some("MONITOR is not supported in the query editor"),
        "SYNC" | "PSYNC" => Some("Replication commands are not supported in the query editor"),
        "QUIT" => Some("QUIT is not needed: close the connection instead"),
        "CLIENT" if sub == "REPLY" => Some("CLIENT REPLY would desynchronise the connection"),
        "HELLO" if !args.is_empty() => Some("HELLO with arguments would change the protocol of the connection"),
        _ => None,
    }
}

/// Commands whose RESP2 reply is a flat list of field/value pairs.
pub fn pairs_reply(name: &str, args: &[String]) -> bool {
    let sub = args.first().map(String::as_str).unwrap_or("");
    match name {
        "HGETALL" | "HELLO" | "FT.INFO" | "TS.INFO" | "BF.INFO" | "CF.INFO" | "CMS.INFO" | "TOPK.INFO"
        | "TDIGEST.INFO" => true,
        "CONFIG" => sub == "GET",
        "XINFO" => sub == "STREAM",
        "MEMORY" => sub == "STATS",
        "ACL" => sub == "GETUSER",
        "CLIENT" => sub == "TRACKINGINFO",
        "FUNCTION" => sub == "STATS",
        "HRANDFIELD" => args.iter().any(|a| a == "WITHVALUES"),
        _ => false,
    }
}

/// Commands whose RESP2 reply is a list of flat field/value lists: one row each.
pub fn table_reply(name: &str, args: &[String]) -> bool {
    let sub = args.first().map(String::as_str).unwrap_or("");
    match name {
        "XINFO" => matches!(sub, "GROUPS" | "CONSUMERS"),
        "MODULE" => sub == "LIST",
        "ACL" => sub == "LOG",
        "FUNCTION" => sub == "LIST",
        "CLUSTER" => sub == "SHARDS",
        _ => false,
    }
}

/// Commands whose reply pairs members with scores.
pub fn scores_reply(name: &str, args: &[String]) -> bool {
    match name {
        "ZPOPMIN" | "ZPOPMAX" => true,
        "ZRANGE" | "ZRANGEBYSCORE" | "ZREVRANGE" | "ZREVRANGEBYSCORE" | "ZUNION" | "ZINTER" | "ZDIFF"
        | "ZRANDMEMBER" => args.iter().any(|a| a == "WITHSCORES"),
        _ => false,
    }
}

/// Stream entry replies: `[[id, [field, value, ...]], ...]`.
pub fn entries_reply(name: &str) -> bool {
    matches!(name, "XRANGE" | "XREVRANGE" | "XCLAIM")
}

/// Commands that may run for long on the server: cancel kills them.
pub fn is_script(name: &str) -> bool {
    matches!(name, "EVAL" | "EVALSHA" | "EVAL_RO" | "EVALSHA_RO")
}

pub fn is_function(name: &str) -> bool {
    matches!(name, "FCALL" | "FCALL_RO")
}

/// Write commands (sorted).
const WRITE: &[&str] = &[
    "APPEND",
    "BF.ADD",
    "BF.INSERT",
    "BF.LOADCHUNK",
    "BF.MADD",
    "BF.RESERVE",
    "BGREWRITEAOF",
    "BGSAVE",
    "BITOP",
    "BLMOVE",
    "BLMPOP",
    "BLPOP",
    "BRPOP",
    "BRPOPLPUSH",
    "BZMPOP",
    "BZPOPMAX",
    "BZPOPMIN",
    "CF.ADD",
    "CF.ADDNX",
    "CF.DEL",
    "CF.INSERT",
    "CF.INSERTNX",
    "CF.LOADCHUNK",
    "CF.RESERVE",
    "CMS.INCRBY",
    "CMS.INITBYDIM",
    "CMS.INITBYPROB",
    "CMS.MERGE",
    "COPY",
    "DEBUG",
    "DECR",
    "DECRBY",
    "DEL",
    "DELEX",
    "EVAL",
    "EVALSHA",
    "EXPIRE",
    "EXPIREAT",
    "FAILOVER",
    "FCALL",
    "FLUSHALL",
    "FLUSHDB",
    "FT.ALIASADD",
    "FT.ALIASDEL",
    "FT.ALIASUPDATE",
    "FT.ALTER",
    "FT.CREATE",
    "FT.DICTADD",
    "FT.DICTDEL",
    "FT.DROPINDEX",
    "FT.SUGADD",
    "FT.SUGDEL",
    "FT.SYNUPDATE",
    "GEOADD",
    "GEOSEARCHSTORE",
    "GETDEL",
    "GETEX",
    "GETSET",
    "HDEL",
    "HEXPIRE",
    "HEXPIREAT",
    "HGETDEL",
    "HGETEX",
    "HINCRBY",
    "HINCRBYFLOAT",
    "HMSET",
    "HPERSIST",
    "HPEXPIRE",
    "HPEXPIREAT",
    "HSET",
    "HSETEX",
    "HSETNX",
    "INCR",
    "INCRBY",
    "INCRBYFLOAT",
    "JSON.ARRAPPEND",
    "JSON.ARRINSERT",
    "JSON.ARRPOP",
    "JSON.ARRTRIM",
    "JSON.CLEAR",
    "JSON.DEL",
    "JSON.FORGET",
    "JSON.MERGE",
    "JSON.MSET",
    "JSON.NUMINCRBY",
    "JSON.NUMMULTBY",
    "JSON.SET",
    "JSON.STRAPPEND",
    "JSON.TOGGLE",
    "LINSERT",
    "LMOVE",
    "LMPOP",
    "LPOP",
    "LPUSH",
    "LPUSHX",
    "LREM",
    "LSET",
    "LTRIM",
    "MIGRATE",
    "MOVE",
    "MSET",
    "MSETEX",
    "MSETNX",
    "PERSIST",
    "PEXPIRE",
    "PEXPIREAT",
    "PFADD",
    "PFDEBUG",
    "PFMERGE",
    "PSETEX",
    "RENAME",
    "RENAMENX",
    "REPLICAOF",
    "RESTORE",
    "RESTORE-ASKING",
    "RPOP",
    "RPOPLPUSH",
    "RPUSH",
    "RPUSHX",
    "SADD",
    "SAVE",
    "SDIFFSTORE",
    "SET",
    "SETBIT",
    "SETEX",
    "SETNX",
    "SETRANGE",
    "SHUTDOWN",
    "SINTERSTORE",
    "SLAVEOF",
    "SMOVE",
    "SPOP",
    "SREM",
    "SUNIONSTORE",
    "SWAPDB",
    "TDIGEST.ADD",
    "TDIGEST.CREATE",
    "TDIGEST.MERGE",
    "TDIGEST.RESET",
    "TOPK.ADD",
    "TOPK.INCRBY",
    "TOPK.RESERVE",
    "TS.ADD",
    "TS.ALTER",
    "TS.CREATE",
    "TS.CREATERULE",
    "TS.DECRBY",
    "TS.DEL",
    "TS.DELETERULE",
    "TS.INCRBY",
    "TS.MADD",
    "UNLINK",
    "VADD",
    "VREM",
    "VSETATTR",
    "XACK",
    "XACKDEL",
    "XADD",
    "XAUTOCLAIM",
    "XCLAIM",
    "XDEL",
    "XDELEX",
    "XREADGROUP",
    "XSETID",
    "XTRIM",
    "ZADD",
    "ZDIFFSTORE",
    "ZINCRBY",
    "ZINTERSTORE",
    "ZMPOP",
    "ZPOPMAX",
    "ZPOPMIN",
    "ZRANGESTORE",
    "ZREM",
    "ZREMRANGEBYLEX",
    "ZREMRANGEBYRANK",
    "ZREMRANGEBYSCORE",
    "ZUNIONSTORE",
];

/// Read-only commands (sorted), so common reads never need a `COMMAND INFO` round trip.
const READ: &[&str] = &[
    "AUTH",
    "BF.CARD",
    "BF.EXISTS",
    "BF.INFO",
    "BF.MEXISTS",
    "BF.SCANDUMP",
    "BITCOUNT",
    "BITFIELD_RO",
    "BITPOS",
    "CF.COUNT",
    "CF.EXISTS",
    "CF.INFO",
    "CF.MEXISTS",
    "CF.SCANDUMP",
    "CMS.INFO",
    "CMS.QUERY",
    "DBSIZE",
    "DISCARD",
    "DUMP",
    "ECHO",
    "EVALSHA_RO",
    "EVAL_RO",
    "EXEC",
    "EXISTS",
    "EXPIRETIME",
    "FCALL_RO",
    "FT.AGGREGATE",
    "FT.EXPLAIN",
    "FT.EXPLAINCLI",
    "FT.INFO",
    "FT.PROFILE",
    "FT.SEARCH",
    "FT.SPELLCHECK",
    "FT.SUGGET",
    "FT.SUGLEN",
    "FT.SYNDUMP",
    "FT.TAGVALS",
    "FT._LIST",
    "GEODIST",
    "GEOHASH",
    "GEOPOS",
    "GEORADIUSBYMEMBER_RO",
    "GEORADIUS_RO",
    "GEOSEARCH",
    "GET",
    "GETBIT",
    "GETRANGE",
    "HELLO",
    "HEXISTS",
    "HEXPIRETIME",
    "HGET",
    "HGETALL",
    "HKEYS",
    "HLEN",
    "HMGET",
    "HPEXPIRETIME",
    "HPTTL",
    "HRANDFIELD",
    "HSCAN",
    "HSTRLEN",
    "HTTL",
    "HVALS",
    "INFO",
    "JSON.ARRINDEX",
    "JSON.ARRLEN",
    "JSON.DEBUG",
    "JSON.GET",
    "JSON.MGET",
    "JSON.OBJKEYS",
    "JSON.OBJLEN",
    "JSON.RESP",
    "JSON.STRLEN",
    "JSON.TYPE",
    "KEYS",
    "LASTSAVE",
    "LCS",
    "LINDEX",
    "LLEN",
    "LOLWUT",
    "LPOS",
    "LRANGE",
    "MGET",
    "MULTI",
    "PFCOUNT",
    "PING",
    "PTTL",
    "PUBLISH",
    "RANDOMKEY",
    "READONLY",
    "READWRITE",
    "RESET",
    "ROLE",
    "SCAN",
    "SCARD",
    "SDIFF",
    "SELECT",
    "SINTER",
    "SINTERCARD",
    "SISMEMBER",
    "SMEMBERS",
    "SMISMEMBER",
    "SORT_RO",
    "SPUBLISH",
    "SRANDMEMBER",
    "SSCAN",
    "STRLEN",
    "SUBSTR",
    "SUNION",
    "TDIGEST.BYRANK",
    "TDIGEST.BYREVRANK",
    "TDIGEST.CDF",
    "TDIGEST.INFO",
    "TDIGEST.MAX",
    "TDIGEST.MIN",
    "TDIGEST.QUANTILE",
    "TDIGEST.RANK",
    "TDIGEST.REVRANK",
    "TDIGEST.TRIMMED_MEAN",
    "TIME",
    "TOPK.COUNT",
    "TOPK.INFO",
    "TOPK.LIST",
    "TOPK.QUERY",
    "TOUCH",
    "TS.GET",
    "TS.INFO",
    "TS.MGET",
    "TS.MRANGE",
    "TS.MREVRANGE",
    "TS.QUERYINDEX",
    "TS.RANGE",
    "TS.REVRANGE",
    "TTL",
    "TYPE",
    "UNWATCH",
    "VCARD",
    "VDIM",
    "VEMB",
    "VGETATTR",
    "VINFO",
    "VLINKS",
    "VRANDMEMBER",
    "VSIM",
    "WAIT",
    "WAITAOF",
    "WATCH",
    "XINFO",
    "XLEN",
    "XPENDING",
    "XRANGE",
    "XREAD",
    "XREVRANGE",
    "ZCARD",
    "ZCOUNT",
    "ZDIFF",
    "ZINTER",
    "ZINTERCARD",
    "ZLEXCOUNT",
    "ZMSCORE",
    "ZRANDMEMBER",
    "ZRANGE",
    "ZRANGEBYLEX",
    "ZRANGEBYSCORE",
    "ZRANK",
    "ZREVRANGE",
    "ZREVRANGEBYLEX",
    "ZREVRANGEBYSCORE",
    "ZREVRANK",
    "ZSCAN",
    "ZSCORE",
    "ZUNION",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn lists_are_sorted_and_disjoint() {
        let mut w = WRITE.to_vec();
        w.sort();
        assert_eq!(w, WRITE);
        let mut r = READ.to_vec();
        r.sort();
        assert_eq!(r, READ);
        for x in WRITE {
            assert!(READ.binary_search(x).is_err(), "{x} in both lists");
        }
    }

    #[test]
    fn classifies() {
        assert_eq!(writes("SET", &a(&["k", "v"])), Some(true));
        assert_eq!(writes("GET", &a(&["k"])), Some(false));
        assert_eq!(writes("SORT", &a(&["k"])), Some(false));
        assert_eq!(writes("SORT", &a(&["K", "STORE", "D"])), Some(true));
        assert_eq!(writes("CONFIG", &a(&["GET", "*"])), Some(false));
        assert_eq!(writes("CONFIG", &a(&["SET", "X", "Y"])), Some(true));
        assert_eq!(writes("MYMODULE.DOIT", &[]), None);
        assert!(refused("SUBSCRIBE", &a(&["ch"])).is_some());
        assert!(refused("HELLO", &[]).is_none());
        assert!(pairs_reply("CONFIG", &a(&["GET", "*"])));
        assert!(scores_reply("ZRANGE", &a(&["K", "0", "-1", "WITHSCORES"])));
        assert!(!scores_reply("ZRANGE", &a(&["K", "0", "-1"])));
    }
}
