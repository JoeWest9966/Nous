//! 判据 3（唯一键真去重）+ 判据 4（`reclaim` 只捞该捞的，穷举）。

use nous_store::fires::Action::{MarkOrphaned, Replay};
use nous_store::{
    reclaim, request_id, Fire, FireState, Inserted, NewTrigger, Store, GRACE_MS,
};

fn open() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().expect("临时目录");
    let store = Store::open(dir.path().join("nous.db")).expect("open");
    store
        .create_trigger(
            NewTrigger { code: "nightly_digest", name: "夜报", spec: "{}" },
            1_000,
        )
        .expect("create");
    (dir, store)
}

fn count(store: &Store) -> i64 {
    store
        .conn()
        .query_row("SELECT count(*) FROM fires", [], |row| row.get(0))
        .expect("count")
}

fn fire(state: FireState, fire_at: i64) -> Fire {
    Fire {
        trigger_code: "nightly_digest".to_string(),
        fire_at,
        state,
        request_id: request_id("nightly_digest", fire_at),
        note: None,
        fired_by: None,
        event: None,
        params: None,
        params_truncated: false,
    }
}

#[test]
fn same_pair_twice_is_still_one_row() {
    let (_dir, store) = open();
    // 判据 3（唯一键 = 幂等的物理保证）：同 (code, fire_at) 再来一次不是错误，
    // 是「已经有了」。去掉 PRIMARY KEY → 行数 2 → 这条红。
    assert_eq!(
        store.record_fire("nightly_digest", 1_700_000_060_000, &nous_store::FireRecord::default()).expect("first"),
        Inserted::New
    );
    assert_eq!(
        store.record_fire("nightly_digest", 1_700_000_060_000, &nous_store::FireRecord::default()).expect("second"),
        Inserted::AlreadyThere
    );
    assert_eq!(count(&store), 1, "唯一键去掉 → 这里变 2");

    // 不同的 fire_at 是新的一笔账。
    assert_eq!(
        store.record_fire("nightly_digest", 1_700_000_120_000, &nous_store::FireRecord::default()).expect("third"),
        Inserted::New
    );
    assert_eq!(count(&store), 2);

    let row = store
        .fire("nightly_digest", 1_700_000_060_000)
        .expect("read")
        .expect("行");
    assert_eq!(row.state, FireState::Pending, "新账一开始是 pending");
    assert_eq!(row.request_id, request_id("nightly_digest", 1_700_000_060_000));
}

#[test]
fn request_id_is_derived_from_code_and_fire_at() {
    assert_eq!(request_id("nightly_digest", 0), "trigger:nightly_digest:0");
    assert_eq!(
        request_id("nt", 1_700_000_060_000),
        "trigger:nt:1700000060000"
    );
}

#[test]
fn pending_within_the_grace_period_is_left_alone() {
    let now = 10 * GRACE_MS;
    for age in [-5 * GRACE_MS, -1, 0, 1, GRACE_MS / 2, GRACE_MS] {
        let row = fire(FireState::Pending, now - age);
        assert!(
            reclaim(std::slice::from_ref(&row), now).is_empty(),
            "宽限期内不动（age={age}，含 fire_at 在未来的情况）"
        );
    }
}

#[test]
fn overdue_pending_is_orphaned_and_then_replayed() {
    let now = 10 * GRACE_MS;
    for age in [GRACE_MS + 1, 2 * GRACE_MS, i64::MAX / 4] {
        let row = fire(FireState::Pending, now - age);
        let actions = reclaim(std::slice::from_ref(&row), now);
        assert_eq!(
            actions,
            vec![
                MarkOrphaned { trigger_code: "nightly_digest".to_string(), fire_at: now - age },
                Replay {
                    trigger_code: "nightly_digest".to_string(),
                    fire_at: now - age,
                    request_id: request_id("nightly_digest", now - age),
                },
            ],
            "先记 orphaned 再重放（顺序写死，age={age}）"
        );
    }
}

#[test]
fn done_is_never_replayed_at_any_age() {
    // 负向哨兵：把 done 也扫进去 → 同一条消息重复提交 → 这条红。
    let now = 10 * GRACE_MS;
    for age in [-5 * GRACE_MS, -1, 0, 1, GRACE_MS, GRACE_MS + 1, 100 * GRACE_MS, i64::MAX / 4] {
        let row = fire(FireState::Done, now - age);
        assert!(
            reclaim(std::slice::from_ref(&row), now).is_empty(),
            "done 永不重放（age={age}）"
        );
    }
}

#[test]
fn orphaned_left_by_a_crash_between_mark_and_submit_is_replayed() {
    // 顺序是「写 orphaned → 重放」；两步之间崩了，下一轮必须补上重放，而不是永远丢了。
    let now = 10 * GRACE_MS;
    for age in [GRACE_MS + 1, 2 * GRACE_MS] {
        let row = fire(FireState::Orphaned, now - age);
        assert_eq!(
            reclaim(std::slice::from_ref(&row), now),
            vec![Replay {
                trigger_code: "nightly_digest".to_string(),
                fire_at: now - age,
                request_id: request_id("nightly_digest", now - age),
            }],
            "已经 orphaned 的不再重复记一次（age={age}）"
        );
    }
}

#[test]
fn reclaim_is_pure_and_keeps_input_order() {
    let now = 10 * GRACE_MS;
    let rows = vec![
        fire(FireState::Done, now - 10 * GRACE_MS),
        fire(FireState::Pending, now - GRACE_MS - 1),
        fire(FireState::Pending, now),
        fire(FireState::Orphaned, now - 3 * GRACE_MS),
    ];
    let first = reclaim(&rows, now);
    let second = reclaim(&rows, now);
    assert_eq!(first, second, "纯函数：同样的 (rows, now) 同样的输出");
    assert_eq!(
        first,
        vec![
            MarkOrphaned { trigger_code: "nightly_digest".to_string(), fire_at: now - GRACE_MS - 1 },
            Replay {
                trigger_code: "nightly_digest".to_string(),
                fire_at: now - GRACE_MS - 1,
                request_id: request_id("nightly_digest", now - GRACE_MS - 1),
            },
            Replay {
                trigger_code: "nightly_digest".to_string(),
                fire_at: now - 3 * GRACE_MS,
                request_id: request_id("nightly_digest", now - 3 * GRACE_MS),
            },
        ],
        "每行按输入顺序，done 与宽限期内的 pending 都不出现"
    );
}

#[test]
fn the_scan_sees_pending_and_orphaned_but_not_done() {
    let (_dir, store) = open();
    store.record_fire("nightly_digest", 100, &nous_store::FireRecord::default()).expect("pending");
    store.record_fire("nightly_digest", 200, &nous_store::FireRecord::default()).expect("orphaned");
    store.record_fire("nightly_digest", 300, &nous_store::FireRecord::default()).expect("done");
    store.mark_orphaned("nightly_digest", 200).expect("mark");
    store.mark_done("nightly_digest", 300).expect("mark");

    let open_fires = store.open_fires().expect("open_fires");
    let shape: Vec<(i64, FireState)> = open_fires.iter().map(|f| (f.fire_at, f.state)).collect();
    assert_eq!(
        shape,
        vec![(100, FireState::Pending), (200, FireState::Orphaned)],
        "done 不进扫描输入，且按 fire_at 升序"
    );
    assert_eq!(store.fires().expect("fires").len(), 3, "fires() 是全量账本");
}

#[test]
fn done_is_terminal_a_later_scan_cannot_downgrade_it() {
    // 判据 4 的另一半：`done` 不只是「这一轮不重放」，而是**任何一轮都碰不到**。
    // `mark_orphaned` 的 `AND state = 'pending'` 就是这条保证；去掉它 → 重放同一条消息 → 红。
    let (_dir, store) = open();
    store.record_fire("nightly_digest", 100, &nous_store::FireRecord::default()).expect("fire");
    store.mark_done("nightly_digest", 100).expect("done");

    store.mark_orphaned("nightly_digest", 100).expect("no-op");
    let row = store.fire("nightly_digest", 100).expect("read").expect("行");
    assert_eq!(row.state, FireState::Done, "done 不许被扫回 orphaned");

    // 再记账（同一拍敲两次）也不许把它退回 pending。
    assert_eq!(
        store.record_fire("nightly_digest", 100, &nous_store::FireRecord::default()).expect("dup"),
        Inserted::AlreadyThere
    );
    assert_eq!(
        store.fire("nightly_digest", 100).expect("read").expect("行").state,
        FireState::Done
    );

    // 于是它永远不进扫描输入。
    assert!(store.open_fires().expect("open_fires").is_empty());
    assert!(reclaim(&store.fires().expect("fires"), 100 + 100 * GRACE_MS).is_empty());
}

#[test]
fn mark_done_and_mark_orphaned_are_idempotent() {
    let (_dir, store) = open();
    store.record_fire("nightly_digest", 100, &nous_store::FireRecord::note("首轮")).expect("fire");

    store.mark_orphaned("nightly_digest", 100).expect("orphaned");
    store.mark_orphaned("nightly_digest", 100).expect("orphaned again");
    assert_eq!(
        store.fire("nightly_digest", 100).expect("read").expect("行").state,
        FireState::Orphaned
    );

    store.mark_done("nightly_digest", 100).expect("done");
    store.mark_done("nightly_digest", 100).expect("done again");
    let row = store.fire("nightly_digest", 100).expect("read").expect("行");
    assert_eq!(row.state, FireState::Done, "重放成功后 done 覆盖 orphaned");
    assert_eq!(row.note.as_deref(), Some("首轮"), "note 不因状态变而丢");
}

// ── #58：观测读口（counts / lastFire / recent / lagMs）──────────────────────

#[test]
fn fire_counts_groups_by_state_from_the_ledger() {
    let (_dir, store) = open();
    // done×2、skipped×1、orphaned×1、pending×1 —— 逐项对上 `GROUP BY state`。
    store.record_fire("nightly_digest", 100, &nous_store::FireRecord::default()).expect("fire");
    store.mark_done("nightly_digest", 100).expect("done");
    store.record_fire("nightly_digest", 200, &nous_store::FireRecord::default()).expect("fire");
    store.mark_done("nightly_digest", 200).expect("done");
    store.record_fire("nightly_digest", 300, &nous_store::FireRecord::default()).expect("fire");
    store.mark_skipped("nightly_digest", 300).expect("skipped");
    store.record_fire("nightly_digest", 400, &nous_store::FireRecord::default()).expect("fire");
    store.mark_orphaned("nightly_digest", 400).expect("orphaned");
    store.record_fire("nightly_digest", 500, &nous_store::FireRecord::default()).expect("fire");

    let counts = store.fire_counts("nightly_digest").expect("fire_counts");
    assert_eq!(counts.done, 2);
    assert_eq!(counts.skipped, 1);
    assert_eq!(counts.orphaned, 1);
    assert_eq!(counts.pending, 1);

    // 对照库：`GROUP BY state` 逐项相等（#58 判据 1 的 store 半边）。
    let mut stmt = store
        .conn()
        .prepare("SELECT state, count(*) FROM fires GROUP BY state")
        .expect("stmt");
    let from_db: std::collections::BTreeMap<String, i64> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("map")
        .collect::<rusqlite::Result<_>>()
        .expect("collect");
    assert_eq!(from_db.get("done"), Some(&2));
    assert_eq!(from_db.get("skipped"), Some(&1));
    assert_eq!(from_db.get("orphaned"), Some(&1));
    assert_eq!(from_db.get("pending"), Some(&1));
}

#[test]
fn fire_counts_is_zero_for_a_trigger_without_ledger_rows() {
    let (_dir, store) = open();
    let counts = store.fire_counts("nightly_digest").expect("fire_counts");
    assert_eq!(counts, nous_store::FireCounts::default());
}

#[test]
fn last_resolved_fire_skips_pending_and_orders_desc() {
    let (_dir, store) = open();
    assert!(store.last_resolved_fire("nightly_digest").expect("r").is_none());

    store.record_fire("nightly_digest", 100, &nous_store::FireRecord::default()).expect("fire");
    store.mark_skipped("nightly_digest", 100).expect("skipped");
    store.record_fire("nightly_digest", 200, &nous_store::FireRecord::default()).expect("fire");
    store.mark_done("nightly_digest", 200).expect("done");
    // pending 的 300 不算「上次点火」。
    store.record_fire("nightly_digest", 300, &nous_store::FireRecord::default()).expect("fire");

    let last = store.last_resolved_fire("nightly_digest").expect("r").expect("行");
    assert_eq!(last.fire_at, 200);
    assert_eq!(last.state, FireState::Done);
}

#[test]
fn recent_fires_orders_desc_and_limits() {
    let (_dir, store) = open();
    for at in [100, 200, 300] {
        store.record_fire("nightly_digest", at, &nous_store::FireRecord::default()).expect("fire");
    }
    let recent = store.recent_fires("nightly_digest", 2).expect("recent");
    let ats: Vec<i64> = recent.iter().map(|fire| fire.fire_at).collect();
    assert_eq!(ats, vec![300, 200], "时间倒序 + limit");
    assert!(store.recent_fires("nightly_digest", 0).expect("r").is_empty());
    assert!(store.recent_fires("nightly_digest", -1).expect("r").is_empty());
    assert!(store.recent_fires("no_such", 10).expect("r").is_empty());
}

// ── #58 判据 3 的纯函数半边：lagMs 注入时钟、手动不推进 tick ────────────────

#[test]
fn scheduler_lag_is_zero_while_heartbeats_arrive() {
    let tick = nous_store::SCHEDULER_TICK_MS;
    // 心跳准点：lastTickAt 恰好 = 上拍 + tick，lag 恒 0。
    for beat in 0..5_i64 {
        let now = (beat + 1) * tick;
        assert_eq!(nous_store::scheduler_lag(now, Some(beat * tick), tick), 0);
    }
    // 晚一点（如 GC 停顿 500ms）：lag 如实上报 500 —— 自报迟到量，不粉饰。
    assert_eq!(nous_store::scheduler_lag(tick + 500, Some(0), tick), 500);
}

#[test]
fn scheduler_lag_grows_when_the_heartbeat_stalls() {
    let tick = nous_store::SCHEDULER_TICK_MS;
    // 心跳停在 0，时钟走到 3×tick：下一拍该响而未响的量是 2×tick。
    assert_eq!(nous_store::scheduler_lag(3 * tick, Some(0), tick), 2 * tick);
    // 卡死 10 分钟：lag 继续长，不封顶 —— 这是「循环卡住」的第一个信号。
    assert_eq!(
        nous_store::scheduler_lag(600_000, Some(0), tick),
        600_000 - tick
    );
    // 一拍都没响过（刚启动）：0，不是无限大。
    assert_eq!(nous_store::scheduler_lag(600_000, None, tick), 0);
}

// ── #114：账本补「被谁 / 什么参数」（fired_by / event / params）+ since 游标 ──────

#[test]
fn a_fire_records_who_fired_it_and_with_what_params() {
    // 排障第一问「谁敲的」：actor 字符串原样落库，读回来一个字不差。
    let (_dir, store) = open();
    let inserted = store
        .record_fire(
            "nightly_digest",
            1_700_000_060_000,
            &nous_store::FireRecord {
                note: None,
                fired_by: Some("webhook:github"),
                event: Some("git.push"),
                params: Some(r#"{"repo":"nous","commits":2}"#),
            },
        )
        .expect("fire");
    assert_eq!(inserted, Inserted::New);

    let row = store
        .fire("nightly_digest", 1_700_000_060_000)
        .expect("read")
        .expect("行");
    assert_eq!(row.fired_by.as_deref(), Some("webhook:github"), "谁敲的");
    assert_eq!(row.event.as_deref(), Some("git.push"), "什么事件");
    assert_eq!(
        row.params.as_deref(),
        Some(r#"{"repo":"nous","commits":2}"#),
        "参数原样落（JSON 字符串，不在这里解释语义）"
    );
    assert!(!row.params_truncated, "没超 4KB 就不许标截断");
}

#[test]
fn a_fire_without_an_actor_or_params_keeps_nulls() {
    // 老调用方（`record_fire`）只有 note：其余三列是 null，不是空串。
    let (_dir, store) = open();
    store.record_fire("nightly_digest", 100, &nous_store::FireRecord::note("首轮")).expect("fire");
    let row = store.fire("nightly_digest", 100).expect("read").expect("行");
    assert_eq!(row.note.as_deref(), Some("首轮"));
    assert_eq!(row.fired_by, None);
    assert_eq!(row.event, None);
    assert_eq!(row.params, None);
    assert!(!row.params_truncated);
}

#[test]
fn params_larger_than_4kb_are_truncated_on_the_way_in() {
    // 一条大 webhook 不许撑爆账本：落库前截到 4KB，并留下「截过」的标记。
    let (_dir, store) = open();
    let huge = format!("{{\"body\":\"{}\"}}", "x".repeat(8 * 1024));
    store
        .record_fire(
            "nightly_digest",
            100,
            &nous_store::FireRecord {
                note: None,
                fired_by: Some("webhook:github"),
                event: Some("git.push"),
                params: Some(&huge),
            },
        )
        .expect("fire");

    let row = store.fire("nightly_digest", 100).expect("read").expect("行");
    let stored = row.params.expect("params");
    assert!(
        stored.len() <= nous_store::fires::PARAMS_MAX_BYTES,
        "落库长度 {} 超过 {} 字节上限",
        stored.len(),
        nous_store::fires::PARAMS_MAX_BYTES
    );
    assert!(row.params_truncated, "截断了就要在回包里说清楚");
    // 截断后的正文是原文的前缀（不是另一份数据）。
    assert!(huge.starts_with(&stored), "截断只许砍尾巴，不许改写正文");

    // 对照库：`length(params)` 也是同一个上限 —— 上限在写入路径上，不只在读的时候。
    let in_db: i64 = store
        .conn()
        .query_row("SELECT length(params) FROM fires WHERE trigger_code = 'nightly_digest'", [], |row| row.get(0))
        .expect("length");
    assert_eq!(in_db as usize, nous_store::fires::PARAMS_MAX_BYTES);
}

#[test]
fn an_event_larger_than_4kb_is_truncated_too() {
    // #114 的票面：事件本身也可能很大 —— event 与 params 各有各的 4KB 上限，
    // `params_truncated` 是「任一被截」，不是「params 被截」。
    let (_dir, store) = open();
    let huge_event = format!("{{\"kind\":\"event\",\"body\":\"{}\"}}", "e".repeat(8 * 1024));
    store
        .record_fire(
            "nightly_digest",
            101,
            &nous_store::FireRecord {
                note: None,
                fired_by: Some("webhook:github"),
                event: Some(&huge_event),
                params: Some(r#"{"repo":"nous"}"#),
            },
        )
        .expect("fire");

    let row = store.fire("nightly_digest", 101).expect("read").expect("行");
    let stored_event = row.event.expect("event");
    assert!(
        stored_event.len() <= nous_store::fires::PARAMS_MAX_BYTES,
        "event 落库长度 {} 超过 {} 字节上限",
        stored_event.len(),
        nous_store::fires::PARAMS_MAX_BYTES
    );
    assert!(huge_event.starts_with(&stored_event), "截断只许砍尾巴，不许改写正文");
    assert!(row.params_truncated, "event 被截了也要说：标记是「任一被截」");
    assert_eq!(
        row.params.as_deref(),
        Some(r#"{"repo":"nous"}"#),
        "params 自己没超上限就不许动它"
    );
}

#[test]
fn params_exactly_at_the_limit_are_not_marked_truncated() {
    // 边界：恰好 4KB 不算超（严格大于才截），免得「刚好够」被当成坏账。
    let (_dir, store) = open();
    let exact = "y".repeat(nous_store::fires::PARAMS_MAX_BYTES);
    store
        .record_fire(
            "nightly_digest",
            100,
            &nous_store::FireRecord { note: None, fired_by: None, event: None, params: Some(&exact) },
        )
        .expect("fire");
    let row = store.fire("nightly_digest", 100).expect("read").expect("行");
    assert_eq!(row.params.as_deref(), Some(exact.as_str()));
    assert!(!row.params_truncated);
}

#[test]
fn since_is_a_strict_fire_at_cursor_and_pages_do_not_overlap() {
    // Desk 宽层「再拉更早 20 条」：第二页与第一页不重叠。
    let (_dir, store) = open();
    for at in [100, 200, 300, 400, 500] {
        store.record_fire("nightly_digest", at, &nous_store::FireRecord::default()).expect("fire");
    }
    let first = store.recent_fires_since("nightly_digest", 2, None).expect("page1");
    let ats: Vec<i64> = first.iter().map(|fire| fire.fire_at).collect();
    assert_eq!(ats, vec![500, 400], "第一页时间倒序");

    let cursor = *ats.last().expect("有游标");
    let second = store.recent_fires_since("nightly_digest", 2, Some(cursor)).expect("page2");
    let ats2: Vec<i64> = second.iter().map(|fire| fire.fire_at).collect();
    assert_eq!(ats2, vec![300, 200], "第二页从游标往前，不与第一页重叠");
    assert!(!ats2.contains(&cursor), "游标那一行只出现一次（严格小于）");

    let third = store.recent_fires_since("nightly_digest", 2, Some(200)).expect("page3");
    assert_eq!(third.iter().map(|f| f.fire_at).collect::<Vec<_>>(), vec![100]);
    let fourth = store.recent_fires_since("nightly_digest", 2, Some(100)).expect("page4");
    assert!(fourth.is_empty(), "翻到头就是空，不是回到第一页");
}

#[test]
fn since_without_a_cursor_behaves_like_the_old_limit_query() {
    let (_dir, store) = open();
    for at in [100, 200, 300] {
        store.record_fire("nightly_digest", at, &nous_store::FireRecord::default()).expect("fire");
    }
    let with_none = store.recent_fires_since("nightly_digest", 2, None).expect("none");
    let old = store.recent_fires("nightly_digest", 2).expect("old");
    assert_eq!(with_none, old, "since 缺省 == 老端点的 limit 语义");
}

#[test]
fn ledger_rows_written_before_the_columns_existed_still_read_back() {
    // 补列之前的老账：`firedBy`/`params` 为 null，读口照常回（不回填、不报错）。
    let dir = tempfile::tempdir().expect("临时目录");
    let path = dir.path().join("nous.db");
    {
        let store = Store::open(&path).expect("open");
        store
            .create_trigger(NewTrigger { code: "nightly_digest", name: "夜报", spec: "{}" }, 1_000)
            .expect("create");
        // 按**补列前**的形状写一行：只有老五列（新列走 DEFAULT NULL）。
        store
            .conn()
            .execute(
                "INSERT INTO fires (trigger_code, fire_at, state, request_id, note)
                 VALUES ('nightly_digest', 7000, 'done', 'trigger:nightly_digest:7000', NULL)",
                [],
            )
            .expect("老形状");
    }
    let store = Store::open(&path).expect("reopen");
    let row = store.fire("nightly_digest", 7000).expect("read").expect("行");
    assert_eq!(row.state, FireState::Done);
    assert_eq!(row.fired_by, None, "老账就当没记");
    assert_eq!(row.event, None);
    assert_eq!(row.params, None);
    assert!(!row.params_truncated, "没截过就是 false，不是 null");
    assert_eq!(store.recent_fires_since("nightly_digest", 10, None).expect("page").len(), 1);
}
