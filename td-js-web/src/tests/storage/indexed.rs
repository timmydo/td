use super::*;

#[test]
fn ranged_cursor_reads_its_own_writes_and_commits_together() {
    run(
        &mut storage(),
        A,
        1,
        r#"
        let log="", same;
        const r=indexedDB.open("tasks");
        r.onupgradeneeded=()=>{
            const s=r.result.createObjectStore("tasks",{keyPath:"k"});
            for(let i=1;i<=5;i++)s.add({k:i,v:"V"+i});
        };
        r.onsuccess=()=>{
            const t=r.result.transaction("tasks","readwrite"), s=t.objectStore("tasks");
            const range=IDBKeyRange.bound(1,5,true,true);
            if(range.includes(5) || !range.includes(2) || range.lower!==1)throw 1;
            const scan=s.openCursor(range);
            scan.onsuccess=()=>{
                const c=scan.result;
                if(!c){log+="end";return}
                if(c.request!==scan || c.source!==s || c.key!==c.primaryKey ||
                    !(c instanceof IDBCursorWithValue) || (same && same!==c))throw 2;
                same=c;
                log+=c.value.v;
                if(c.key===2) {
                    const req=c.update({k:2,get v(){
                        try{s.clear();throw 5}catch(e){if(e.name!=="TransactionInactiveError")throw e}
                        return "B";
                    }});
                    if(req.source!==c)throw 3;
                    c.continue(4);
                    if(scan.readyState!=="pending")throw 4;
                    try{c.continue();throw 5}catch(e){if(e.name!=="InvalidStateError")throw e}
                } else {c.delete();c.continue()}
            };
            t.oncomplete=()=>{
                const read=r.result.transaction("tasks").objectStore("tasks");
                const rev=read.openKeyCursor(IDBKeyRange.lowerBound(2),"prev");
                rev.onsuccess=()=>{
                    const c=rev.result;
                    if(c) {
                        try{c.delete();throw 6}catch(e){if(e.name!=="ReadOnlyError")throw e}
                        log+=c.key;c.advance(2);
                    }
                    else x.textContent=log;
                };
                const values=read.getAll(IDBKeyRange.upperBound(3));
                values.onsuccess=()=>{for(const row of values.result)log+=row.v};
            };
        };
    "#,
        "V2V4end5V1BV32",
    );
}

#[test]
fn range_deletes_and_aborted_cursors_never_publish_partial_edits() {
    run(
        &mut storage(),
        A,
        1,
        r#"
        const r=indexedDB.open("items");
        r.onupgradeneeded=()=>{
            const s=r.result.createObjectStore("items");
            for(const k of [1,2,3,"a","b"])s.put(k,k);
        };
        r.onsuccess=()=>{
            const t=r.result.transaction("items","readwrite"), s=t.objectStore("items");
            try{IDBKeyRange.bound("a",1);throw 1}catch(e){if(e.name!=="DataError")throw e}
            s.delete(IDBKeyRange.bound(2,"a"));
            const found=s.getAllKeys();
            found.onsuccess=()=>{if(found.result.join(",")!=="1,b")throw 2};
            const scan=s.openCursor();
            let applied=false;
            scan.onsuccess=()=>{
                const change=scan.result.update("changed");
                change.onsuccess=()=>{applied=true;t.abort()};
            };
            t.onabort=()=>{
                if(!applied)throw 3;
                const req=r.result.transaction("items").objectStore("items").getAll();
                req.onsuccess=()=>x.textContent=req.result.join(",");
            };
        };
    "#,
        "1,2,3,a,b",
    );
}

fn run(store: &mut Storage, origin: &str, tab: u64, script: &str, expected: &str) {
    let markup = format!(
        "<p id=x>before</p><script>const x=document.getElementById('x'); {script}</script>"
    );
    let mut page = open(store, origin, tab, &markup);
    assert_eq!(page.next_timer_ms(), Some(0), "{script}");
    let mut host = Clock::default();
    for _ in 0..32 {
        let Some(at) = page.next_timer_ms() else {
            break;
        };
        host.ms = at;
        assert!(page.run_due_timer(store, &mut host).unwrap());
    }
    assert!(page.next_timer_ms().is_none());
    let tree = page.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_eq!(first(&tree, by_id(&tree, "x")), expected, "{script}");
    assert_eq!(page.errors(), 0, "{script}");
}

#[test]
fn upgrade_chained_requests_and_graph_snapshots() {
    run(
        &mut storage(),
        A,
        1,
        r#"
    const r=indexedDB.open("graph",3);
    if(!(r instanceof IDBOpenDBRequest) || r.readyState!=="pending") throw 0;
    clearTimeout(1);
    let log="";
    r.onupgradeneeded=e=>{
        const db=e.target.result;
        log+=e.oldVersion+"->"+e.newVersion;
        if(db!==r.result || r.transaction.mode!=="versionchange")throw 1;
        const s=db.createObjectStore("records",{keyPath:"id",autoIncrement:true});
        const v={a:"snap",n:7n}; v.self=v;
        const put=s.add(v);
        v.a="later";
        put.onsuccess=()=>{log+=":"+put.result;};
        r.transaction.oncomplete=()=>{log+="+"};
    };
    r.addEventListener("success",e=>{
        const db=r.result;
        if(!db.objectStoreNames.contains("records") || db.version!==3 || r.transaction!==null) throw 2;
        const tx=db.transaction(["records"]);
        const s=tx.objectStore("records");
        const get=s.get(1);
        get.onsuccess=()=>{
            const row=get.result;
            if(row!==row.self || row.id!==1 || row.n!==7n)throw 3;
            row.a="edited";
            s.getAll().onsuccess=e=>{log+=e.target.result[0].a};
        };
        tx.oncomplete=()=>{x.textContent=log;};
    });
    "#,
        "0->3:1+snap",
    );
}

const INIT: &str = r#"
    const r=indexedDB.open('users');
    r.onupgradeneeded=()=>r.result.createObjectStore('s').add('old','key');
    r.onsuccess=()=>x.textContent='created';
"#;
const READ: &str = r#"
    const r=indexedDB.open('users');
    r.onupgradeneeded=e=>{x.textContent="new";r.transaction.abort()};
    r.onsuccess=()=>r.result.transaction('s').objectStore('s').get('key').onsuccess=e=>{
      x.textContent=e.target.result;
    };
"#;

#[test]
fn shared_origin_clear_private_and_tab_lifecycle() {
    let mut store = storage();
    run(&mut store, A, 1, INIT, "created");
    store.close_tab(1);
    run(&mut store, A, 2, READ, "old");
    run(&mut store, "http://a.example", 2, READ, "new");
    run(&mut storage(), A, 2, READ, "new");
    store.clear();
    run(&mut store, A, 2, READ, "new");
}

#[test]
fn abort_rolls_back_all_operations_and_schema() {
    let mut store = storage();
    run(&mut store, A, 1, INIT, "created");
    run(
        &mut store,
        A,
        1,
        r#"
      const r=indexedDB.open("users");
      r.onsuccess=()=>{
        const tx=r.result.transaction("s","readwrite"),s=tx.objectStore("s");
        s.put("changed","key");
        s.add("oops","key");
        tx.onabort=()=>{x.textContent=tx.error.name};
      };
    "#,
        "ConstraintError",
    );
    run(
        &mut store,
        A,
        1,
        r#"
      const r=indexedDB.open("users",2);
      r.onupgradeneeded=()=>{r.result.deleteObjectStore("s");r.transaction.abort();};
      r.onerror=()=>x.textContent=r.error.name;
    "#,
        "AbortError",
    );
    run(&mut store, A, 1, READ, "old");
}

#[test]
fn no_ambient_grant() {
    let session = load(
        r#"<script>
        if ("indexedDB" in window || "IDBRequest" in window) throw 1;
    </script>"#,
        &mut Clock::default(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(session.errors(), 0);
}

#[test]
fn key_order_error_cancellation_read_only_and_later_requests() {
    run(
        &mut storage(),
        A,
        1,
        r#"
        const r=indexedDB.open('keys');
        if(indexedDB.cmp(0,'0')!==-1 || indexedDB.cmp(-0,0)!==0)throw 1;
        r.onupgradeneeded=()=>{
            const s=r.result.createObjectStore('data',{autoIncrement:true});
            s.put('s','a');
            s.put('n',2);
            s.add('next');
            s.add('duplicate',2).onerror=e=>e.preventDefault();
            s.add('x',-1);
            s.delete('a');
        };
        r.onsuccess=()=>{
            const tx=r.result.transaction('data'), s=tx.objectStore('data');
            try{s.clear();throw 2;}catch(e){if(e.name!=="ReadOnlyError")throw e;}
            let log="";
            s.getAllKeys().onsuccess=e=>{log=e.target.result.join(',')};
            s.getAll(undefined,2).onsuccess=e=>{log+=':'+e.target.result.join(',')};
            s.count().onsuccess=e=>{log+=':'+e.target.result};
            s.getKey(3).onsuccess=e=>{log+=':'+e.target.result};
            tx.oncomplete=()=>{
                try{s.get(2);throw 3;}catch(e){if(e.name!=="TransactionInactiveError")throw e;}
                x.textContent=log;
            };
        };
    "#,
        "-1,2,3:x,n:3:3",
    );
}

#[test]
fn stale_connection_cannot_write_after_recreation_at_the_same_version() {
    let mut db = storage();
    run(&mut db, A, 1, INIT, "created");
    run(
        &mut db,
        A,
        1,
        r#"
        const r=indexedDB.open('users');
        r.onsuccess=()=>{
            const first=r.result;
            indexedDB.deleteDatabase('users');
            const next=indexedDB.open('users',1);
            next.onupgradeneeded=()=>next.result.createObjectStore('s').add('old','key');
            const tx=first.transaction('s','readwrite');
            tx.objectStore('s').put("bad","key");
            tx.onabort=()=>x.textContent=tx.error.name;
        };
    "#,
        "InvalidStateError",
    );
    run(&mut db, A, 1, READ, "old");
}

#[test]
fn quota_and_cloning_errors_leave_the_old_value_intact() {
    let mut db = storage();
    run(&mut db, A, 1, INIT, "created");
    run(
        &mut db,
        A,
        1,
        r#"
        const r=indexedDB.open("users");
        r.onsuccess=()=>{
            const tx=r.result.transaction('s','readwrite'), s=tx.objectStore('s');
            try{s.put(()=>0,0);throw 1;}catch(e){if(e.name!=="DataCloneError")throw e;}
            s.put("bad","key");
            s.put('x'.repeat(150000),1);
            s.put('y'.repeat(150000),2);
            tx.onabort=()=>x.textContent=tx.error.name;
        };
    "#,
        "QuotaExceededError",
    );
    run(&mut db, A, 1, READ, "old");
}

#[test]
fn storage_properties_and_modified_prototypes_cannot_reach_private_records() {
    let mut db = storage();
    run(
        &mut db,
        A,
        1,
        r#"
        localStorage.users='forged';
        const r=indexedDB.open("users");
        Object.defineProperty(Array.prototype,"0",{set(){throw 1;}});
        Object.prototype.toJSON=()=>{throw 2;};
        JSON.parse=JSON.stringify=Object.defineProperty=()=>{throw 3;};
        r.onupgradeneeded=()=>{
            const s=r.result.createObjectStore("s");
            s.put("old","key");
        };
        r.onsuccess=()=>{
            x.textContent=localStorage.users;
            localStorage.clear();
        };
    "#,
        "forged",
    );
    run(&mut db, A, 1, READ, "old");
}

#[test]
fn replacement_shares_the_web_storage_limit_and_is_atomic() {
    let mut db = storage();
    run(&mut db, A, 1, INIT, "created");
    run(
        &mut db,
        A,
        1,
        r#"
        localStorage.a='x'.repeat(2620000);
        const r=indexedDB.open("users");
        r.onsuccess=()=>{
            const tx=r.result.transaction("s","readwrite");
            tx.objectStore("s").put("y".repeat(4096),"key");
            tx.onabort=()=>x.textContent=tx.error.name;
        };
    "#,
        "QuotaExceededError",
    );
    run(&mut db, A, 1, READ, "old");
}

#[test]
fn clear_between_request_and_execution_rejects_a_stale_handle() {
    let mut db = storage();
    run(&mut db, A, 1, INIT, "created");
    let mut page = open(
        &mut db,
        A,
        1,
        r#"<p id=x>before</p><script>
        const r=indexedDB.open("users");
        r.onsuccess=()=>{
            const tx=r.result.transaction("s","readwrite");
            tx.objectStore("s").put("stale","key");
            tx.onabort=()=>document.getElementById("x").textContent=tx.error.name;
        };
    </script>"#,
    );
    let mut host = Clock::default();
    assert!(page.run_due_timer(&mut db, &mut host).unwrap());
    db.clear();
    run(&mut db, A, 2, INIT, "created");
    assert!(page.run_due_timer(&mut db, &mut host).unwrap());
    let tree = page.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_eq!(first(&tree, by_id(&tree, "x")), "InvalidStateError");
    run(&mut db, A, 2, READ, "old");
}

#[test]
fn active_windows_upgrade_and_request_abort() {
    run(
        &mut storage(),
        A,
        1,
        r#"
        const r=indexedDB.open('users');
        let log='';
        r.onupgradeneeded=()=>{
            const db=r.result, tx=r.transaction;
            const s=db.createObjectStore('a',{keyPath:'id',autoIncrement:true});
            db.createObjectStore('b');
            try{s.add({id:undefined});throw 1;}catch(e){if(e.name!=='DataError')throw e;}
            s.add({}).onsuccess=()=>{if(r.transaction!==tx)throw 2;};
        };
        r.onsuccess=()=>{
            const db=r.result;
            function later(){
                try{s.put({});throw 3;}catch(e){if(e.name!=='TransactionInactiveError')throw e;}
                try{tx.commit();throw 4;}catch(e){if(e.name!=='InvalidStateError')throw e;}
                log+='-';
            }
            setTimeout(later);
            const tx=db.transaction(['b','a'],'readwrite'), s=tx.objectStore('a');
            if(tx.objectStoreNames.join()!=='a,b')throw 5;
            queueMicrotask(later);
            s.add({id:1}).onerror=()=>tx.abort();
            tx.onabort=()=>{
                if(tx.error!==null)throw 6;
                const done=db.transaction('a','readwrite');
                done.objectStore('a').clear();
                done.commit();
                done.oncomplete=()=>x.textContent=log;
            };
        };
    "#,
        "--",
    );
}

#[test]
fn rollback_and_delete_report_versions_and_preserve_the_error() {
    let mut db = storage();
    run(&mut db, A, 1, INIT, "created");
    run(
        &mut db,
        A,
        1,
        r#"
        const r=indexedDB.open('users',3);
        let log="";
        r.onupgradeneeded=()=>{
            const db=r.result;
            const s=db.createObjectStore('a');
            s.add(1,1);
            s.add(2,1);
            r.transaction.onabort=()=>{log=db.version+db.objectStoreNames.join();};
        };
        r.onerror=()=>{
            log+=r.error.name;
            const up=indexedDB.open('users',2);
            up.onsuccess=()=>{
                const old=indexedDB.open('users',1);
                old.onerror=()=>{log+=old.error.name;};
                const del=indexedDB.deleteDatabase('users');
                del.onsuccess=e=>x.textContent=log+e.oldVersion+e.newVersion;
            };
        };
    "#,
        "1sConstraintErrorVersionError2null",
    );
}

#[test]
fn handlers_and_deleted_stores_check_before_user_getters() {
    run(
        &mut storage(),
        A,
        1,
        r#"
        const r=indexedDB.open('users');
        r.onupgradeneeded=()=>{
            const db=r.result;
            const s=db.createObjectStore('a');
            db.deleteObjectStore('a');
            let calls=0;
            const bait={get keyPath(){calls++;return 'id';}};
            const getter=Object.getOwnPropertyDescriptor(IDBTransaction.prototype,'oncomplete').get;
            for(const f of [()=>getter.call(r),()=>getter.call(window),()=>db.createObjectStore.call({},'s',bait),
                ()=>db.createObjectStore('s',42)]) {
                try{f();throw 1;}catch(e){if(!(e instanceof TypeError))throw e;}
            }
            try{s.put(bait,1);throw 2;}catch(e){if(e.name!=='InvalidStateError')throw e;}
            x.textContent=String(calls);
        };
    "#,
        "0",
    );
}

#[test]
fn a_throwing_request_listener_aborts_the_whole_transaction() {
    let mut db = storage();
    run(&mut db, A, 1, INIT, "created");
    let mut page = open(
        &mut db,
        A,
        1,
        r#"<p id=x>before</p><script>
        const r=indexedDB.open("users");
        r.onsuccess=()=>{
            const tx=r.result.transaction("s","readwrite");
            tx.objectStore("s").put("bad","key").onsuccess=()=>{throw 1;};
            tx.onabort=()=>document.getElementById("x").textContent=tx.error.name;
        };
    </script>"#,
    );
    let mut host = Clock::default();
    assert!(page.run_due_timer(&mut db, &mut host).unwrap());
    assert!(page.run_due_timer(&mut db, &mut host).unwrap());
    let tree = page.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_eq!(first(&tree, by_id(&tree, "x")), "AbortError");
    assert_eq!(page.errors(), 1);
    run(&mut db, A, 2, READ, "old");
}
