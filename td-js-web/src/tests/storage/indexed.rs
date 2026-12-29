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
                    try{c.continue();throw 5}catch(e){
                        if(!(e instanceof DOMException)||e.name!=="InvalidStateError"||e.code!==11)throw e;
                    }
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
            s.put('x'.repeat(1200000),1).onsuccess=()=>s.put('y'.repeat(1200000),2);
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

/// Databases do not share the areas' quota, and a database is taken at its
/// bound of text, refused past it whole.
#[test]
fn a_database_is_kept_at_its_bound_beside_a_full_local_storage() {
    let mut db = storage();
    run(&mut db, A, 1, INIT, "created");
    // The names, the keys and the framing take less than 1,000 units.
    for (units, expected) in [
        ((2 << 20) - 1000, "kept"),
        ((2 << 20) - 20, "QuotaExceededError"),
        ((2 << 20) + 1, "put QuotaExceededError"),
    ] {
        let script = format!(
            r#"
        if(!localStorage.a)localStorage.a='x'.repeat(2620000);
        const r=indexedDB.open("users");
        r.onsuccess=()=>{{
            const tx=r.result.transaction("s","readwrite"), s=tx.objectStore("s");
            tx.oncomplete=()=>x.textContent="kept";
            tx.onabort=()=>x.textContent=tx.error.name;
            try{{s.put("y".repeat({units}),"big");}}
            catch(e){{tx.oncomplete=()=>x.textContent="put "+e.name;}}
        }};
    "#
        );
        run(&mut db, A, 1, &script, expected);
    }
    run(&mut db, A, 1, READ, "old");
}

/// As many records as an application keeps, in one transaction and read
/// back by key.
#[test]
fn thousands_of_records_are_written_and_sought() {
    let mut db = storage();
    let began = std::time::Instant::now();
    run(
        &mut db,
        A,
        1,
        r#"
        const r=indexedDB.open("many");
        r.onupgradeneeded=()=>{
            const s=r.result.createObjectStore("s",{keyPath:"id"});
            let i=0;
            const more=()=>{
                for(let j=0;j<1000;j++,i++)s.put({id:(i*7919)%4000,text:"record "+i});
                if(i<4000)s.count().onsuccess=more;
            };
            more();
        };
        r.onsuccess=()=>x.textContent="made";
    "#,
        "made",
    );
    let made = began.elapsed();
    let began = std::time::Instant::now();
    run(
        &mut db,
        A,
        1,
        r#"
        const r=indexedDB.open("many");
        r.onsuccess=()=>{
            const s=r.result.transaction("s").objectStore("s");
            let log="";
            s.count().onsuccess=e=>log+=e.target.result;
            s.get(3919).onsuccess=e=>log+=" "+e.target.result.text;
            s.getAllKeys(IDBKeyRange.bound(1999,2001)).onsuccess=e=>log+=" "+e.target.result;
            s.openKeyCursor(IDBKeyRange.upperBound(12.5),"prev").onsuccess=e=>log+=" "+e.target.result?.key;
            s.openKeyCursor(IDBKeyRange.lowerBound(3999,true)).onsuccess=e=>{
                x.textContent=log+" "+e.target.result;
            };
        };
    "#,
        "4000 record 1 1999,2000,2001 12 null",
    );
    run(
        &mut db,
        A,
        1,
        r#"
        const r=indexedDB.open("many");
        r.onsuccess=()=>{
            const s=r.result.transaction("s","readwrite").objectStore("s");
            s.delete(IDBKeyRange.bound(100,3899));
            let missed=0;
            for(let i=0;i<2000;i++)s.get(200+i).onsuccess=e=>{if(e.target.result===undefined)missed++;};
            s.count().onsuccess=e=>x.textContent=missed+" "+e.target.result;
        };
    "#,
        "2000 200",
    );
    eprintln!(
        "4000 records: made in {made:?}, read in {:?}",
        began.elapsed()
    );
}

/// Each bound of a range, open and closed, on a key kept and between keys,
/// as `getAllKeys`, `get`, `count`, both cursors and `delete` see it.
#[test]
fn a_range_ends_where_its_bounds_say() {
    let mut db = storage();
    run(
        &mut db,
        A,
        1,
        r#"
        const r=indexedDB.open("ranges"), R=IDBKeyRange;
        r.onupgradeneeded=()=>{
            const s=r.result.createObjectStore("s");
            for(const k of [5,1,3,"b",2,4,"a"])s.put("v"+k,k);
        };
        r.onsuccess=()=>{
            const s=r.result.transaction("s","readwrite").objectStore("s");
            const log=[], say=(q,f=x=>x)=>q.onsuccess=e=>log.push(f(e.target.result)??"none");
            say(s.getAllKeys(R.bound(2,4)));
            say(s.getAllKeys(R.bound(2,4,true,true)));
            say(s.getAllKeys(R.bound(1.5,3.5)));
            say(s.getAllKeys(R.lowerBound(4,true)));
            say(s.getAllKeys(R.upperBound(2,true)));
            say(s.count(R.bound(3.1,3.9)));
            say(s.get(3.5));
            say(s.get(R.lowerBound(5,true)));
            say(s.getKey(R.upperBound(0)));
            say(s.openKeyCursor(R.upperBound(4,true),"prev"),c=>c.key);
            say(s.openKeyCursor(R.bound(3.1,3.9)));
            say(s.openKeyCursor(R.bound(3.1,3.9),"prev"));
            s.delete(R.bound(2,4,true));
            s.delete(R.bound(6,7));
            s.delete("b");
            say(s.getAllKeys());
            s.count().onsuccess=()=>x.textContent=log.join(" ");
        };
    "#,
        "2,3,4 3 2,3 5,a,b 1 0 none va none 3 none none 1,2,5,a",
    );
}

#[derive(Default)]
struct Kept {
    /// How often an origin was refused for its own bound.
    full: std::cell::Cell<usize>,
    clock: Clock,
    images: std::cell::RefCell<std::collections::BTreeMap<String, Vec<u8>>>,
    reads: std::cell::Cell<usize>,
    /// Reads fail, as on a disk that refuses.
    unread: std::cell::Cell<bool>,
}
impl Databases for Kept {
    fn read(&self, origin: &str, out: &mut td_alloc::BudgetVec<u8>) -> Result<(), Termination> {
        self.reads.set(self.reads.get() + 1);
        if self.unread.get() {
            return Err(Termination::Cancelled);
        }
        if let Some(image) = self.images.borrow().get(origin) {
            out.try_extend_from_slice(image)?;
        }
        Ok(())
    }
    fn write(&self, origin: &str, image: &[u8]) -> bool {
        self.images.borrow_mut().insert(origin.into(), image.into());
        true
    }
    fn full(&self, _origin: &str) {
        self.full.set(self.full.get() + 1);
    }
}
impl Host for Kept {
    fn print(&mut self, s: StrView<'_>) {
        self.clock.print(s);
    }
    fn utc_offset_seconds(&self, at: i64) -> i32 {
        self.clock.utc_offset_seconds(at)
    }
    fn now(&mut self) -> u64 {
        self.clock.now()
    }
    fn wall_time_ms(&mut self) -> i64 {
        self.clock.wall_time_ms()
    }
    fn deadline(&self) -> Option<u64> {
        None
    }
    fn cancelled(&self) -> bool {
        false
    }
    fn random_u64(&mut self) -> u64 {
        0
    }
    fn allow_compile_strings(&self) -> bool {
        false
    }
}
impl PageHost for Kept {
    fn databases(&self) -> Option<&dyn Databases> {
        Some(self)
    }
}

/// Runs `script` in a page of `origin` until nothing waits: what `x` shows.
fn turn(store: &mut Storage, host: &mut Kept, tab: u64, origin: &str, script: &str) -> String {
    let markup = format!(
        "<p id=x>before</p><script>const x=document.getElementById('x'); {script}</script>"
    );
    let options = EngineOptions {
        hash_key: [1, 2],
        stress: false,
        verify: false,
        print: false,
    };
    let memory = Budget::new(32 << 20).unwrap();
    let mut page = store
        .load(origin, tab, &markup, &memory, options, host)
        .unwrap()
        .unwrap();
    while let Some(at) = page.next_timer_ms() {
        host.clock.ms = at;
        page.run_due_timer(store, host).unwrap();
    }
    let tree = page.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    first(&tree, by_id(&tree, "x")).to_owned()
}

/// An origin's image as its host keeps it, of one database.
fn image(name: &str, wire: &str) -> Vec<u8> {
    let mut image = b"IDB1".to_vec();
    image.extend_from_slice(&1u64.to_le_bytes());
    for text in [name, wire] {
        image.extend_from_slice(&(text.len() as u32).to_le_bytes());
        image.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    }
    image
}

/// As many rows as a page's memory reads back, and none past them: the one
/// refused leaves all as they were, and the host is told whose bound it was.
#[test]
fn a_database_has_the_rows_a_page_can_read() {
    let keys: Vec<String> = (0..16_384).map(|n| n.to_string()).collect();
    let values = vec![r#""[7,[]]""#; keys.len()].join(",");
    let wire = format!(
        r#"[2,1,1,[["s",null,false,1,[{}],[{values}]]]]"#,
        keys.join(",")
    );
    let mut host = Kept::default();
    host.images.borrow_mut().insert(A.into(), image("d", &wire));
    let mut store = storage();
    let mut put = |host: &mut Kept, key: usize| {
        let script = format!(
            r#"const r=indexedDB.open("d");
        r.onsuccess=()=>{{
            const t=r.result.transaction("s","readwrite"), s=t.objectStore("s");
            s.put(8,{key});
            s.count().onsuccess=e=>x.textContent=e.target.result;
            t.oncomplete=()=>x.textContent+=" kept";
            t.onabort=()=>x.textContent+=" "+t.error.name;
        }};"#
        );
        turn(&mut store, host, 1, A, &script)
    };
    assert_eq!(put(&mut host, 16_383), "16384 kept");
    assert_eq!(host.full.get(), 0);
    let before = host.images.borrow().get(A).cloned();
    assert_eq!(put(&mut host, 16_384), "16385 QuotaExceededError");
    assert_eq!(host.full.get(), 1);
    assert!(before.is_some() && before == host.images.borrow().get(A).cloned());
}

/// A database kept as one graph, as before rows were lists, is read whole,
/// and kept as lists by the next commit; infinite keys pass through both.
#[test]
fn a_database_kept_as_a_graph_is_read_and_kept_as_lists() {
    let wire = concat!(
        r#"[[0],[[-1,["stores",[1],"version",3,"generation",1]],[1,["0",[2]]],"#,
        r#"[-1,["name","s","path",null,"auto",false,"next",1,"rows",[3]]],"#,
        r#"[3,["0",[4],"1",[5],"2",[6]]],"#,
        r#"[2,["0",[-1,"-Infinity"],"1","[\"low\",[]]"]],"#,
        r#"[2,["0",2,"1","[\"two\",[]]"]],"#,
        r#"[2,["0","k","1","[\"text\",[]]"]]]]"#,
    );
    let image = image("d", wire);
    let mut store = storage();
    let mut host = Kept::default();
    host.images.borrow_mut().insert(A.into(), image);
    let read = r#"
        const r=indexedDB.open("d");
        r.onsuccess=()=>{
            const s=r.result.transaction("s","readwrite").objectStore("s");
            let log="";
            s.getAllKeys().onsuccess=e=>log+=e.target.result.join();
            s.getAll().onsuccess=e=>log+=" "+e.target.result.join();
            s.get(-Infinity).onsuccess=e=>log+=" "+e.target.result;
            s.put("high",Infinity).onsuccess=()=>x.textContent=log+" "+r.result.version;
        };"#;
    let shown = turn(&mut store, &mut host, 1, A, read);
    assert_eq!(shown, "-Infinity,2,k low,two,text low 3");
    let kept = host.images.borrow().get(A).unwrap().clone();
    let kept: Vec<u16> = kept
        .get(12 + 4 + 2 + 4..)
        .unwrap()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|two| u16::from_le_bytes(*two))
        .collect();
    let kept = String::from_utf16(&kept).unwrap();
    assert!(
        kept.starts_with(r#"[2,3,1,[["s",null,false,1,[[-1],2,[1],"k"],["#),
        "{kept}"
    );
    // Read from the host again, in a store that holds nothing yet.
    let shown = turn(&mut storage(), &mut host, 1, A, read);
    assert_eq!(shown, "-Infinity,2,Infinity,k low,two,high,text low 3");
    // A later form is told as one, stays, and can be deleted.
    let later = {
        let mut images = host.images.borrow_mut();
        let image = images.get_mut(A).unwrap();
        let at = image.windows(4).position(|at| at == b"[\x002\0").unwrap();
        *image.get_mut(at + 2).unwrap() = b'3';
        image.clone()
    };
    let open = r#"const r=indexedDB.open("d"); r.onsuccess=()=>x.textContent="open";
        r.onerror=()=>x.textContent=r.error.name;"#;
    let shown = turn(&mut storage(), &mut host, 1, A, open);
    assert_eq!(shown, "UnknownError");
    assert_eq!(host.images.borrow().get(A), Some(&later));
    let remove = r#"indexedDB.deleteDatabase("d").onsuccess=()=>x.textContent="gone";"#;
    let shown = turn(&mut storage(), &mut host, 1, A, remove);
    assert_eq!(shown, "gone");
}

/// Only what waits counts against a transaction, not what it has done: a
/// cursor walks past any count of waiting requests, and a write follows
/// each step.
#[test]
fn a_transaction_does_more_than_may_wait_in_it() {
    let mut db = storage();
    run(
        &mut db,
        A,
        1,
        r#"
        const r=indexedDB.open("long");
        r.onupgradeneeded=()=>{
            const s=r.result.createObjectStore("s");
            let i=0;
            const more=()=>{
                for(let j=0;j<1000;j++)s.put(i,i++);
                if(i<5000)s.count().onsuccess=more;
            };
            more();
        };
        r.onsuccess=()=>{
            const s=r.result.transaction("s","readwrite").objectStore("s");
            let sum=0;
            s.openCursor().onsuccess=e=>{
                const c=e.target.result;
                if(!c) {x.textContent="walked "+sum;return;}
                sum++;
                if(c.key%2)c.delete();
                c.continue();
            };
        };
    "#,
        "walked 5000",
    );
}

/// Writes that wait hold at most what a commit could keep, and the refusal
/// is one the page can catch.
#[test]
fn what_waits_in_a_transaction_is_bounded_by_its_text() {
    let mut db = storage();
    run(
        &mut db,
        A,
        1,
        r#"
        const r=indexedDB.open("wide");
        r.onupgradeneeded=()=>{
            const s=r.result.createObjectStore("s"), text="y".repeat(1000000);
            let n=0, name="";
            try {for(;;n++)s.put(text,0);}
            catch(e){name=e.name;}
            s.clear();
            s.put("small",0);
            r.onsuccess=()=>x.textContent=n+" "+name;
        };
    "#,
        "2 QuotaExceededError",
    );
    run(
        &mut db,
        A,
        1,
        r#"
        const r=indexedDB.open("busy");
        r.onupgradeneeded=()=>{
            const s=r.result.createObjectStore("s");
            let n=0, name="";
            try {for(;;n++)s.count();}
            catch(e){name=e.name;}
            r.onsuccess=()=>x.textContent=n+" "+name;
        };
    "#,
        "4096 QuotaExceededError",
    );
}

/// Long keys count as values do: those that wait, and those a commit would
/// keep, are refused with an error the page can catch, and it goes on.
#[test]
fn long_keys_count_against_a_databases_text() {
    let mut db = storage();
    run(
        &mut db,
        A,
        1,
        r#"
        const long=n=>String.fromCharCode(97+n).repeat(1000000);
        const r=indexedDB.open("keys");
        r.onupgradeneeded=()=>{
            const s=r.result.createObjectStore("s");
            let n=0, name="";
            try {for(;n<20;n++)s.put(1,long(n));}
            catch(e){name=e.name;}
            x.textContent=n+" "+name;
        };
        r.onsuccess=()=>{
            // Each waits alone; the commit has them all.
            const t=r.result.transaction("s","readwrite"), s=t.objectStore("s");
            let n=2;
            const more=()=>{if(n<12)s.put(1,long(n++)).onsuccess=more;};
            more();
            t.onabort=()=>x.textContent+=" "+n+" "+t.error.name;
        };
    "#,
        "2 QuotaExceededError 12 QuotaExceededError",
    );
}

/// A host's databases are let go here when memory runs short and read
/// again when used; another origin's page never finds its own refused.
#[test]
fn kept_databases_leave_memory_and_come_back() {
    let mut store = storage();
    let mut host = Kept::default();
    let page = |script: &str| {
        format!("<p id=x>before</p><script>const x=document.getElementById('x'); {script}</script>")
    };
    let fill = page(
        r#"const r=indexedDB.open("d");
        r.onupgradeneeded=()=>r.result.createObjectStore("s").put("z".repeat(1000000),1);
        r.onsuccess=()=>x.textContent="filled";"#,
    );
    let start = |store: &mut Storage, host: &mut Kept, tab: u64, origin: &str, text: &str| {
        let options = EngineOptions {
            hash_key: [1, 2],
            stress: false,
            verify: false,
            print: false,
        };
        let script = Budget::new(32 << 20).unwrap();
        let mut page = store
            .load(origin, tab, text, &script, options, host)
            .unwrap()
            .unwrap();
        while let Some(at) = page.next_timer_ms() {
            host.clock.ms = at;
            page.run_due_timer(store, host).unwrap();
        }
        page
    };
    let shown = |page: &mut StoredSession| {
        let tree = page.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
        first(&tree, by_id(&tree, "x")).to_owned()
    };
    // Each two megabytes of the store's sixteen, in a tab of its own.
    for tab in 0..12u64 {
        let mut page = start(
            &mut store,
            &mut host,
            tab,
            &format!("https://s{tab}.test"),
            &fill,
        );
        assert_eq!(shown(&mut page), "filled", "{tab}");
    }
    assert_eq!(store.open().count(), 12);
    let reads = host.reads.get();
    let read = page(
        r#"const r=indexedDB.open("d");
        r.onsuccess=()=>r.result.transaction("s").objectStore("s").get(1).onsuccess=
            e=>x.textContent=e.target.result.length;"#,
    );
    let mut page = start(&mut store, &mut host, 0, "https://s0.test", &read);
    assert_eq!(shown(&mut page), "1000000");
    assert!(host.reads.get() > reads, "let go, and read again");
    // A tab gone elsewhere no longer has the first origin open.
    start(
        &mut store,
        &mut host,
        0,
        "https://else.test",
        "<script>1</script>",
    );
    assert!(!store.open().any(|o| o == "https://s0.test"));
    assert!(store.open().any(|o| o == "https://else.test"));
    store.close_tab(5);
    assert!(!store.open().any(|o| o == "https://s5.test"));
}

/// Those done are not among those waiting, however few they are.
#[test]
fn a_callback_queues_as_many_requests_as_may_wait() {
    let mut db = storage();
    run(
        &mut db,
        A,
        1,
        r#"
        const r=indexedDB.open("burst");
        r.onupgradeneeded=()=>{
            const s=r.result.createObjectStore("s");
            let n=0, name="";
            for(let i=0;i<9;i++)s.count();
            s.count().onsuccess=()=>{
                try {for(;;n++)s.count();}
                catch(e){name=e.name;}
            };
            s.count();
            r.onsuccess=()=>x.textContent=n+" "+name;
        };
    "#,
        "4095 QuotaExceededError",
    );
}

/// What the running page may not let go is let go before the next page's
/// databases are read, not after they found no room.
#[test]
fn room_is_made_before_an_origins_databases_are_read() {
    // Two origins' databases are within half of it. Beside them and a third's
    // localStorage there is no room to read one's more, which takes twice its size.
    let memory = Budget::new(4 * crate::DATABASE_BYTES + (2 << 20)).unwrap();
    let mut store = Storage::new(&memory).unwrap();
    let mut host = Kept::default();
    let most = "w".repeat(crate::DATABASE_BYTES / 2 - 64);
    for origin in ["https://a.test", "https://b.test", "https://c.test"] {
        let kept = image("d", &most);
        host.images.borrow_mut().insert(origin.into(), kept);
    }
    let shown = r#"x.textContent="read";"#;
    let mut page =
        |tab, origin: &str, script: &str| turn(&mut store, &mut host, tab, origin, script);
    assert_eq!(page(0, "https://a.test", shown), "read");
    assert_eq!(page(1, "https://b.test", shown), "read");
    let fill = r#"localStorage.setItem("k","z".repeat(2600000));x.textContent="kept";"#;
    assert_eq!(page(2, "https://else.test", fill), "kept");
    assert_eq!(page(3, "https://c.test", shown), "read");
}

/// A value too large is refused with its error also when the databases have
/// been let go and cannot be read back.
#[test]
fn a_refusal_needs_no_databases_read() {
    let mut store = storage();
    let mut host = Kept::default();
    let options = EngineOptions {
        hash_key: [1, 2],
        stress: false,
        verify: false,
        print: false,
    };
    let memory = Budget::new(32 << 20).unwrap();
    let markup = r#"<p id=x>before</p><script>
        const x=document.getElementById("x"), r=indexedDB.open("d");
        r.onupgradeneeded=()=>r.result.createObjectStore("s");
        r.onsuccess=()=>{
            x.textContent="open";
            setTimeout(()=>{
                const s=r.result.transaction("s","readwrite").objectStore("s");
                const large="z".repeat(3000000);
                try {s.put(large,1);} catch(e) {x.textContent=e.name;}
            },1000000);
        };
    </script>"#;
    let mut page = store
        .load("https://a.test", 99, markup, &memory, options, &mut host)
        .unwrap()
        .unwrap();
    while let Some(at) = page.next_timer_ms().filter(|at| *at < 1_000_000) {
        host.clock.ms = at;
        page.run_due_timer(&mut store, &mut host).unwrap();
    }
    let fill = r#"const r=indexedDB.open("d");
        r.onupgradeneeded=()=>r.result.createObjectStore("s").put("z".repeat(1000000),1);
        r.onsuccess=()=>x.textContent="filled";"#;
    for tab in 0..12 {
        let origin = format!("https://s{tab}.test");
        assert_eq!(turn(&mut store, &mut host, tab, &origin, fill), "filled");
    }
    host.unread.set(true);
    let at = page.next_timer_ms().unwrap();
    host.clock.ms = at;
    page.run_due_timer(&mut store, &mut host).unwrap();
    let tree = page.snapshot(&Budget::new(2 << 20).unwrap()).unwrap();
    assert_eq!(first(&tree, by_id(&tree, "x")), "QuotaExceededError");
    assert_eq!(host.full.get(), 1);
    // The databases were let go: what needs them now is refused.
    let reads = host.reads.get();
    assert!(
        page.next_timer_ms().is_none() || {
            host.clock.ms += 1000;
            page.run_due_timer(&mut store, &mut host).is_err() && host.reads.get() > reads
        }
    );
}
