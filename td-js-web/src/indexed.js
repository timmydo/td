// The storage grant is borrowed exclusively for a whole task. Run one
// transaction per private task, publishing its snapshot only on commit.
((native,codec,dataRecord,post,defer,Target,Event,register,handler,dispatch,constant)=>{
    "use strict";
    const create=Object.create, define=Object.defineProperty, read=Object.getOwnPropertyDescriptor;
    const plain=Object.setPrototypeOf, array=Array.isArray, text=String, apply=Reflect.apply;
    const floor=Math.floor, safe=Number.isSafeInteger, includes=String.prototype.includes;
    const stringify=JSON.stringify, parse=JSON.parse, most=1/0;
    // Moves dense rows as one block, and calls nothing a page can replace.
    const move=Array.prototype.copyWithin;
    const slots=new WeakMap(), get=WeakMap.prototype.get, put=WeakMap.prototype.set;
    const Failure=Error, Bad=TypeError;
    // A transaction reads and a commit writes a whole database, as JSON of
    // its names, keys and encoded values. Its text, the values within one
    // record and the requests waiting are bounded by the script memory.
    const maxWire=2097152, maxValues=32768, maxRequests=4096, maxStores=64, format=2;
    // A row takes more than a kilobyte of it however short.
    const maxRows=16384;
    function failure(name) {
        const e=new Failure(name);
        define(e,"name",{__proto__:null,value:name,configurable:true});
        return e;
    }
    // Refused for what one site may keep, which the window tells the person.
    function quota() {
        storage("full");
        return failure("QuotaExceededError");
    }
    function string(s) {
        if(typeof s==="symbol") throw new Bad("Expected a string");
        return text(s);
    }
    function slot(object,type) {
        const s=apply(get,slots,[object]);
        if(!s || s.type!==type) throw new Bad("Illegal invocation");
        return s;
    }
    function expose(type,state,open=false) {
        const obj=create((open?IDBOpenDBRequest:type).prototype);
        if(type!==IDBObjectStore && type!==IDBFactory && type!==IDBCursor && type!==IDBKeyRange)
            register(obj,null,open?IDBOpenDBRequest:type);
        state.type=type;
        state.object=obj;
        apply(put,slots,[obj,state]);
        return obj;
    }
    function send(s,event,t=null) {
        if(t)t.active=true;
        try {
            return dispatch(s.object,event,true,s.object,t?()=>{
                if(!t.aborted) t.aborted=failure("AbortError");
            }:undefined);
        } finally {
            if(t)t.active=false;
        }
    }
    function versionEvent(type,oldVersion,newVersion) {
        const e=new Event(type);
        constant(e,"oldVersion",oldVersion);
        constant(e,"newVersion",newVersion);
        return e;
    }
    function request(tx,source,open=false) {
        const r={__proto__:null,tx,source,done:false,result:undefined,error:null};
        expose(IDBRequest,r,open);
        return r;
    }
    function finish(r,result,error=null,tx=null,event=undefined) {
        r.done=true;
        r.result=result;
        r.error=error;
        return send(r,event??new Event(error?"error":"success",{__proto__:null,cancelable:!!error}),tx);
    }
    function result(object) {
        const r=slot(object,IDBRequest);
        if(!r.done) throw failure("InvalidStateError");
        return r;
    }
    class IDBRequest extends Target {
        constructor(){throw new Bad("Illegal constructor")}
        get readyState(){return slot(this,IDBRequest).done?"done":"pending"}
        get source(){return slot(this,IDBRequest).source}
        get transaction(){return slot(this,IDBRequest).tx}
        get error(){return result(this).error}
        get result(){return result(this).result}
    }
    class IDBOpenDBRequest extends IDBRequest {}

    function storage(op,key,value) {
        return native("storage",2,op,key,value);
    }
    // Rows are two lists in key order, not an object each. JSON has no
    // infinite number: a list of its sign stands for one.
    function load(name) {
        const saved=storage("get",name);
        if(saved===null)return null;
        let from=parse(saved);
        const data={__proto__:null,version:0,generation:0,stores:list()};
        if(from[0]!==format) {
            // A later form is refused, not misread.
            if(typeof from[0]==="number")throw failure("UnknownError");
            // As kept before: one graph, an array for each row.
            from=codec.decode(saved);
            data.version=from.version;
            data.generation=from.generation;
            for(let i=0;i<from.stores.length;i++) {
                const s=from.stores[i], keys=list(), values=list();
                for(let j=0;j<s.rows.length;j++) {
                    keys[j]=s.rows[j][0];
                    values[j]=s.rows[j][1];
                }
                data.stores[i]={__proto__:null,name:s.name,path:s.path,auto:s.auto,next:s.next,keys,values};
            }
            return data;
        }
        data.version=from[1];
        data.generation=from[2];
        from=from[3];
        for(let i=0;i<from.length;i++) {
            const s=from[i], keys=plain(s[4],null), values=plain(s[5],null);
            if(keys.length && typeof keys[0]==="object")keys[0]=keys[0][0]*most;
            const last=seat(keys,"");
            if(last<keys.length && typeof keys[last]==="object")keys[last]=most;
            data.stores[i]={__proto__:null,name:s[0],path:s[1],auto:s[2],next:s[3],keys,values};
        }
        return data;
    }
    function bounded(value) {
        let saved;
        try {saved=codec.encode(value,undefined,undefined,maxWire,maxValues);}
        catch (_) {throw quota();}
        if(saved.length>maxWire)throw quota();
        return saved;
    }
    // What a key takes of the text a database holds.
    function units(k){return typeof k==="string"?k.length:0}
    // Ends the use of `db.data`.
    function commit(db) {
        const stores=list();
        let text=0, rows=0;
        for(let i=0;i<db.data.stores.length;i++) {
            const s=db.data.stores[i], keys=s.keys, values=s.values;
            rows+=values.length;
            for(let j=0;j<values.length;j++)text+=values[j].length+units(keys[j]);
            // Refused before it is written once more in memory.
            if(text>maxWire || rows>maxRows)throw quota();
            const last=seat(keys,most);
            if(last<keys.length && keys[last]===most)keys[last]=plain([1],null);
            if(keys.length && keys[0]===-most)keys[0]=plain([-1],null);
            stores[i]=plain([s.name,s.path,s.auto,s.next,keys,values],null);
        }
        const saved=stringify(plain([format,db.data.version,db.data.generation,stores],null));
        if(saved.length>maxWire)throw quota();
        if(!storage("set",db.name,saved))
            throw failure("QuotaExceededError");
    }
    function list(){return plain([],null)}
    function field(object,key,value) {
        define(object,key,{__proto__:null,value,enumerable:true,writable:true,configurable:true});
    }
    function insert(items,index,value) {
        const n=items.length;
        field(items,n,value);
        if(index===n)return;
        apply(move,items,[index+1,index,n]);
        field(items,index,value);
    }
    function remove(items,index,n=1) {
        apply(move,items,[index,index+n]);
        items.length-=n;
    }
    function find(schema,name) {
        for(let i=0;i<schema.length;i++) if(schema[i].name===name) return i;
        return -1;
    }
    function names(schema) {
        const out=[];
        for(let i=0;i<schema.length;i++) field(out,i,schema[i].name);
        define(out,"contains",{__proto__:null,value:name=>{
            const key=string(name);
            for(let i=0;i<out.length;i++) if(out[i]===key)return true;
            return false;
        }});
        define(out,"item",{__proto__:null,value:i=>{i=i>>>0;return i<out.length?out[i]:null}});
        return out;
    }
    function schema(data) {
        const stores=list();
        for(let i=0;i<data.stores.length;i++) {
            const s=data.stores[i];
            stores[i]={__proto__:null,name:s.name,path:s.path,auto:s.auto,deleted:false};
        }
        return stores;
    }
    function database(name,data) {
        const db={__proto__:null,name,generation:data.generation,version:data.version,
            stores:schema(data),upgrade:null,closed:false,data:null};
        expose(IDBDatabase,db);
        return db;
    }
    function open(name,version,remove) {
        const r=request(null,null,true);
        post(()=>{
            let data=null;
            try {data=load(name);}
            catch(_) {
                if(!remove) {
                    finish(r,undefined,failure("UnknownError"));
                    return;
                }
            }
            const old=data?data.version:0;
            if(remove) {
                if(!storage("remove",name)) {
                    finish(r,undefined,failure("QuotaExceededError"));
                    return;
                }
                finish(r,undefined,null,null,versionEvent("success",old,null));
                return;
            }
            const next=version??(old||1);
            if(old>next) {
                finish(r,undefined,failure("VersionError"));
                return;
            }
            if(!data) data={__proto__:null,stores:list(),version:0,generation:0};
            if(old!==next) {
                data.version=next;
                data.generation=storage("generation");
            }
            const db=database(name,data);
            if(old!==next) {
                const t=transaction(db,db.stores,"versionchange");
                t.previous=schema(data);
                db.upgrade=t;
                db.data=data;
                r.done=true;
                r.result=db.object;
                r.tx=t.object;
                send(r,versionEvent("upgradeneeded",old,next),t);
                run(t,old);
                r.tx=null;
                if(t.aborted || db.closed) {
                    db.closed=true;
                    finish(r,undefined,t.aborted && t.aborted!==true?t.aborted:failure("AbortError"));
                    return;
                }
            }
            finish(r,db.object);
        });
        return r.object;
    }
    function key(k) {
        if((typeof k==="number" && k===k) || typeof k==="string")return k===0?0:k;
        throw failure("DataError");
    }
    function cmp(a,b) {
        if(typeof a!==typeof b)return typeof a==="number"?-1:1;
        return a===b?0:a<b?-1:1;
    }
    class IDBFactory {
        constructor(){throw new Bad("Illegal constructor")}
        open(name,version=undefined) {
            slot(this,IDBFactory);
            if(!arguments.length) throw new Bad("Expected database name");
            const n=string(name);
            if(version!==undefined) {
                version=floor(+version);
                if(!safe(version)||version<1) throw new Bad("Invalid version");
            }
            return open(n,version,false);
        }
        deleteDatabase(name) {
            slot(this,IDBFactory);
            if(!arguments.length) throw new Bad("Expected database name");
            return open(string(name),undefined,true);
        }
        cmp(a,b) {slot(this,IDBFactory);return cmp(key(a),key(b));}
    }
    function upgrading(object) {
        const db=slot(object,IDBDatabase);
        if(db.closed || !db.upgrade) throw failure("InvalidStateError");
        active(db.upgrade);
        return db;
    }
    class IDBDatabase extends Target {
        constructor(){throw new Bad("Illegal constructor")}
        get name(){return slot(this,IDBDatabase).name}
        get version(){return slot(this,IDBDatabase).version}
        get objectStoreNames(){return names(slot(this,IDBDatabase).stores)}
        close(){slot(this,IDBDatabase).closed=true}
        createObjectStore(name,options=undefined) {
            slot(this,IDBDatabase);
            if(options!=null && typeof options!=="object" && typeof options!=="function")throw new Bad("Expected store options");
            if(!arguments.length)throw new Bad("Expected store name");
            name=string(name);
            const keyPath=options?.keyPath;
            if(array(keyPath))throw failure("NotSupportedError");
            const path=keyPath==null?null:string(keyPath), auto=!!options?.autoIncrement;
            if(path!==null && (!path || apply(includes,path,["."])))throw failure("NotSupportedError");
            const db=upgrading(this);
            if(find(db.stores,name)>=0)throw failure("ConstraintError");
            if(db.stores.length>=maxStores)throw failure("QuotaExceededError");
            const info={__proto__:null,name,path,auto,deleted:false};
            let i=0;
            while(i<db.stores.length && db.stores[i].name<name)i++;
            insert(db.stores,i,info);
            insert(db.data.stores,i,{__proto__:null,name,path,auto,next:1,keys:list(),values:list()});
            return store(db.upgrade,info);
        }
        deleteObjectStore(name) {
            slot(this,IDBDatabase);
            if(!arguments.length)throw new Bad("Expected store name");
            name=string(name);
            const db=upgrading(this), i=find(db.stores,name);
            if(i<0)throw failure("NotFoundError");
            db.stores[i].deleted=true;
            remove(db.stores,i);
            remove(db.data.stores,i);
        }
        transaction(names,mode="readonly") {
            if(!arguments.length)throw new Bad("Expected store name");
            const db=slot(this,IDBDatabase), wanted=list();
            if(array(names)) {
                const count=names.length;
                if(count>maxStores)throw failure("QuotaExceededError");
                for(let i=0;i<count;i++) wanted[i]=string(names[i]);
            } else wanted[0]=string(names);
            mode=string(mode);
            if(mode!=="readonly" && mode!=="readwrite")throw new Bad("Invalid transaction mode");
            if(db.closed || db.upgrade)throw failure("InvalidStateError");
            if(!wanted.length)throw failure("InvalidAccessError");
            const scope=list();
            for(let i=0;i<wanted.length;i++) {
                const at=find(db.stores,wanted[i]);
                if(at<0)throw failure("NotFoundError");
                if(find(scope,wanted[i])<0) {
                    let j=0;
                    while(j<scope.length && scope[j].name<wanted[i])j++;
                    insert(scope,j,db.stores[at]);
                }
            }
            const t=transaction(db,scope,mode);
            t.active=true;
            defer(()=>{t.active=false;});
            post(()=>run(t));
            return t.object;
        }
    }

    function transaction(db,scope,mode) {
        const t={__proto__:null,db,scope,mode,requests:list(),handles:list(),
            done:false,committing:false,active:false,aborted:null,waiting:0,ran:0};
        expose(IDBTransaction,t);
        return t;
    }
    function active(t) {
        if(!t.active || t.done || t.committing || t.aborted)throw failure("TransactionInactiveError");
    }
    function store(t,info) {
        for(let i=0;i<t.handles.length;i++) {
            if(t.handles[i].info===info)return t.handles[i].object;
        }
        const s={__proto__:null,t,info};
        t.handles[t.handles.length]=s;
        return expose(IDBObjectStore,s);
    }
    function run(t,old=undefined) {
        const db=t.db;
        try {
            if(t.mode!=="versionchange" && !t.aborted) {
                db.data=load(db.name);
                if(db.data?.generation!==db.generation) {
                    db.closed=true;
                    throw failure("InvalidStateError");
                }
            }
            while(!t.aborted && t.ran<t.requests.length) {
                const pending=t.requests[t.ran];
                t.requests[t.ran++]=null;
                t.waiting-=pending.text;
                // Those done are let go, many at a time; they do not count (`crowded`).
                if(t.ran===t.requests.length || t.ran===1024) {
                    remove(t.requests,0,t.ran);
                    t.ran=0;
                }
                let value;
                try {value=execute(db.data,pending);}
                catch(e) {
                    if(!finish(pending.r,undefined,e,t)) {
                        if(!t.aborted)t.aborted=e;
                        send(t,new Event("error"));
                    }
                    continue;
                }
                finish(pending.r,value,null,t);
            }
            if(!t.aborted && t.mode!=="readonly")commit(db);
        } catch(e) {t.aborted=e;}
        t.done=true;
        db.data=null;
        db.upgrade=null;
        if(t.aborted) {
            if(t.mode==="versionchange") {
                db.closed=true;
                db.version=old;
                db.stores=t.previous;
                t.scope=db.stores;
            }
            while(t.ran<t.requests.length) finish(t.requests[t.ran++].r,undefined,failure("AbortError"));
        }
        t.previous=null;
        t.requests.length=t.ran=0;
        t.handles.length=0;
        send(t,new Event(t.aborted?"abort":"complete"));
    }
    class IDBTransaction extends Target {
        constructor(){throw new Bad("Illegal constructor")}
        get db(){return slot(this,IDBTransaction).db.object}
        get mode(){return slot(this,IDBTransaction).mode}
        get error(){const t=slot(this,IDBTransaction);return t.aborted===true?null:t.aborted}
        get objectStoreNames(){return names(slot(this,IDBTransaction).scope)}
        objectStore(name) {
            const t=slot(this,IDBTransaction);
            name=string(name);
            if(t.done||t.aborted)throw failure("InvalidStateError");
            const at=find(t.scope,name);
            if(at<0)throw failure("NotFoundError");
            return store(t,t.scope[at]);
        }
        abort(){
            const t=slot(this,IDBTransaction);
            if(t.done||t.aborted||t.committing)throw failure("InvalidStateError");
            t.aborted=true;
        }
        commit(){
            const t=slot(this,IDBTransaction);
            if(!t.active||t.done||t.aborted||t.committing)throw failure("InvalidStateError");
            t.committing=true;
        }
    }
    function within(r,k) {
        if(r.lower!==undefined) {
            const n=cmp(k,r.lower);
            if(n<0 || (n===0 && r.lowerOpen))return false;
        }
        if(r.upper!==undefined) {
            const n=cmp(k,r.upper);
            if(n>0 || (n===0 && r.upperOpen))return false;
        }
        return true;
    }
    function range(lower,upper,lowerOpen,upperOpen) {
        if(lower!==undefined && upper!==undefined) {
            const n=cmp(lower,upper);
            if(n>0 || (n===0 && (lowerOpen || upperOpen)))throw failure("DataError");
        }
        const state={__proto__:null,lower,upper,lowerOpen:!!lowerOpen,upperOpen:!!upperOpen};
        return expose(IDBKeyRange,state);
    }
    class IDBKeyRange {
        constructor(){throw new Bad("Illegal constructor")}
        static only(k){return range(key(k),key(k),false,false)}
        static lowerBound(k,open=false){return range(key(k),undefined,open,true)}
        static upperBound(k,open=false){return range(undefined,key(k),true,open)}
        static bound(a,b,lo=false,hi=false){return range(key(a),key(b),lo,hi)}
        get lower(){return slot(this,IDBKeyRange).lower}
        get upper(){return slot(this,IDBKeyRange).upper}
        get lowerOpen(){return slot(this,IDBKeyRange).lowerOpen}
        get upperOpen(){return slot(this,IDBKeyRange).upperOpen}
        includes(k){return within(slot(this,IDBKeyRange),key(k))}
    }
    function query(k) {
        if(k===undefined)return null;
        const r=apply(get,slots,[k]);
        if(r && r.type===IDBKeyRange)return r;
        return {__proto__:null,lower:key(k),upper:k,lowerOpen:false,upperOpen:false};
    }
    function startCursor(source,k,direction,keys) {
        const s=slot(source,IDBObjectStore), t=s.t;
        direction=string(direction);
        if(direction!=="next" && direction!=="nextunique" && direction!=="prev" && direction!=="prevunique")
            throw new Bad("Invalid cursor direction");
        active(t);
        if(s.info.deleted)throw failure("InvalidStateError");
        const r=request(t.object,source), c={__proto__:null,s,r,direction,keys,
            reverse:direction==="prev" || direction==="prevunique",
            range:query(k===null?undefined:k),positioned:false,k:undefined,value:undefined};
        const obj=expose(IDBCursor,c);
        if(!keys)plain(obj,IDBCursorWithValue.prototype);
        schedule(c,undefined,1);
        return r.object;
    }
    // Whether as many requests wait as may: the ones run are not among them.
    function crowded(t) {return t.requests.length-t.ran>=maxRequests;}
    function schedule(c,target,n) {
        const t=c.s.t;
        if(crowded(t))throw failure("QuotaExceededError");
        c.positioned=false;
        c.r.done=false;
        c.r.result=undefined;
        t.requests[t.requests.length]={__proto__:null,r:c.r,info:c.s.info,op:"cursor",text:0,c,target,n};
    }
    function stepCursor(p,keys,values) {
        const c=p.c, step=c.reverse?-1:1;
        let left=p.n;
        // Re-seek by primary key. Earlier requests may have changed the rows.
        let i=c.reverse?keys.length-1:0;
        const from=c.k!==undefined?c.k:c.range?(c.reverse?c.range.upper:c.range.lower):undefined;
        if(from!==undefined) {
            i=seat(keys,from);
            if(c.reverse && i===keys.length)i--;
        }
        for(;i>=0 && i<keys.length;i+=step) {
            const k=keys[i];
            if(c.range && !within(c.range,k)) {
                const last=c.reverse?c.range.lower:c.range.upper;
                if(last!==undefined && cmp(k,last)*step>=0)break;
                continue;
            }
            if(c.k!==undefined && cmp(k,c.k)*step<=0)continue;
            if(p.target!==undefined && cmp(k,p.target)*step<0)continue;
            if(--left)continue;
            c.k=k;
            c.value=c.keys?undefined:codec.decode(values[i]);
            c.positioned=true;
            return c.object;
        }
        c.k=undefined;
        c.value=undefined;
        return null;
    }
    function ready(c,write=false) {
        active(c.s.t);
        if(write && c.s.t.mode==="readonly")throw failure("ReadOnlyError");
        if(c.s.info.deleted || !c.positioned || (write && c.keys))throw failure("InvalidStateError");
    }
    class IDBCursor {
        constructor(){throw new Bad("Illegal constructor")}
        get source(){return slot(this,IDBCursor).s.object}
        get request(){return slot(this,IDBCursor).r.object}
        get direction(){return slot(this,IDBCursor).direction}
        get key(){return slot(this,IDBCursor).k}
        get primaryKey(){return slot(this,IDBCursor).k}
        continue(target=undefined) {
            const c=slot(this,IDBCursor);
            ready(c);
            if(target!==undefined && cmp(key(target),c.k)*(c.reverse?-1:1)<=0)throw failure("DataError");
            schedule(c,target,1);
        }
        advance(n) {
            const c=slot(this,IDBCursor);
            n=floor(+n);
            if(!(n>0 && n<=4294967295))throw new Bad("Invalid advance count");
            ready(c);
            schedule(c,undefined,n);
        }
        update(value) {
            const c=slot(this,IDBCursor);
            if(!arguments.length)throw new Bad("Expected a value");
            ready(c,true);
            return enqueue(c.s.object,"put",c.s.info.path===null?c.k:undefined,value,undefined,c);
        }
        delete() {
            const c=slot(this,IDBCursor);
            ready(c,true);
            return enqueue(c.s.object,"delete",c.k,undefined,undefined,c);
        }
    }
    class IDBCursorWithValue extends IDBCursor {
        get value(){
            const c=slot(this,IDBCursor);
            if(c.keys)throw new Bad("Expected value cursor");
            return c.value;
        }
    }
    function enqueue(object,op,k,value,count,cursor=undefined) {
        const s=slot(object,IDBObjectStore), t=s.t, info=s.info;
        active(t);
        if(info.deleted)throw failure("InvalidStateError");
        const write=op==="put"||op==="add";
        if(t.mode==="readonly" && (write || op==="delete" || op==="clear"))
            throw failure("ReadOnlyError");
        if(write) {
            if(info.path!==null && k!==undefined)throw failure("DataError");
            t.active=false;
            try {value=codec.encode(value,undefined,dataRecord,maxWire,maxValues,quota);}
            finally {t.active=true;}
            if(value.length>maxWire)throw quota();
            if(info.path!==null) {
                const item=codec.decode(value);
                if(item===null || typeof item!=="object")throw failure("DataError");
                const own=read(item,info.path);
                if(own)k=key(own.value);
            }
            if(k===undefined && !info.auto)throw failure("DataError");
        } else if(op==="getAll"||op==="getAllKeys"||op==="count") {
            if(k===null)k=undefined;
            if(count!==undefined) {
                count=floor(+count);
                if(!(count>=0 && count<=4294967295))throw new Bad("Invalid count");
            }
        } else if(op!=="clear" && k===undefined)throw failure("DataError");
        const range=write?null:query(k);
        if(write && k!==undefined)k=key(k);
        if(cursor) {
            ready(cursor,true);
            if(k!==cursor.k)throw failure("DataError");
        }
        active(t);
        if(info.deleted)throw failure("InvalidStateError");
        // More waiting than a commit could keep is refused, not held.
        const text=write?value.length+units(k):0;
        if(crowded(t) || t.waiting+text>maxWire)
            throw failure("QuotaExceededError");
        t.waiting+=text;
        const r=request(t.object,cursor?cursor.object:object);
        t.requests[t.requests.length]={__proto__:null,op,info,k,value,text,count,r,range};
        return r.object;
    }
    // The first of `keys`, in order, at or past `k`.
    function seat(keys,k) {
        let low=0, high=keys.length;
        while(low<high) {
            const middle=(low+high)>>>1;
            if(cmp(keys[middle],k)<0)low=middle+1;
            else high=middle;
        }
        return low;
    }
    function execute(data,p) {
        if(p.info.deleted)throw failure("InvalidStateError");
        const store=data.stores[find(data.stores,p.info.name)], keys=store.keys, values=store.values, op=p.op;
        if(op==="clear"){keys.length=0;values.length=0;return;}
        if(op==="cursor")return stepCursor(p,keys,values);
        let k=p.k, value=p.value;
        if((op==="put"||op==="add") && k===undefined) {
            k=store.next;
            if(!safe(k))throw failure("ConstraintError");
            if(store.path!==null) {
                const item=codec.decode(value);
                field(item,store.path,k);
                value=bounded(item);
            }
        }
        if(op==="put"||op==="add") {
            const at=seat(keys,k);
            const found=at<keys.length && keys[at]===k;
            if(found && op==="add")throw failure("ConstraintError");
            if(store.auto && typeof k==="number" && k>=store.next)store.next=floor(k)+1;
            if(found)values[at]=value;
            else {insert(keys,at,k);insert(values,at,value);}
            return k;
        }
        const r=p.range;
        let at=0, end=keys.length;
        if(r) {
            if(r.lower!==undefined) {
                at=seat(keys,r.lower);
                if(r.lowerOpen && at<end && keys[at]===r.lower)at++;
            }
            if(r.upper!==undefined) {
                end=seat(keys,r.upper);
                if(!r.upperOpen && end<keys.length && keys[end]===r.upper)end++;
            }
        }
        if(op==="get")return at<end?codec.decode(values[at]):undefined;
        if(op==="getKey")return at<end?keys[at]:undefined;
        const n=end>at?end-at:0;
        if(op==="delete") {
            if(n) {remove(keys,at,n);remove(values,at,n);}
            return;
        }
        if(op==="count")return n;
        const all=[];
        for(let i=0;i<n && (!p.count || i<p.count);i++) {
            field(all,i,op==="getAllKeys"?keys[at+i]:codec.decode(values[at+i]));
        }
        return all;
    }
    class IDBObjectStore {
        constructor(){throw new Bad("Illegal constructor")}
        get name(){return slot(this,IDBObjectStore).info.name}
        get keyPath(){return slot(this,IDBObjectStore).info.path}
        get autoIncrement(){return slot(this,IDBObjectStore).info.auto}
        get transaction(){return slot(this,IDBObjectStore).t.object}
        put(value,key=undefined) {
            if(!arguments.length)throw new Bad("Expected a value");
            return enqueue(this,"put",key,value);
        }
        add(value,key=undefined) {
            if(!arguments.length)throw new Bad("Expected a value");
            return enqueue(this,"add",key,value);
        }
        get(query){return enqueue(this,"get",query)}
        getKey(query){return enqueue(this,"getKey",query)}
        delete(query){return enqueue(this,"delete",query)}
        clear(){return enqueue(this,"clear")}
        openCursor(query=undefined,direction="next"){return startCursor(this,query,direction,false)}
        openKeyCursor(query=undefined,direction="next"){return startCursor(this,query,direction,true)}
        count(query=undefined){return enqueue(this,"count",query)}
        getAll(query=undefined,count=undefined){return enqueue(this,"getAll",query,undefined,count)}
        getAllKeys(query=undefined,count=undefined){return enqueue(this,"getAllKeys",query,undefined,count)}
    }

    function install(type,events) {
        for(let i=0;i<events.length;i++)handler(type.prototype,type,events[i],type===IDBRequest?IDBOpenDBRequest:undefined);
        define(type.prototype,Symbol.toStringTag,{value:type.name,configurable:true});
        define(globalThis,type.name,{value:type,writable:true,configurable:true});
    }
    install(IDBFactory,[]);
    install(IDBRequest,["success","error"]);
    install(IDBOpenDBRequest,["upgradeneeded","blocked"]);
    install(IDBDatabase,["error","abort","versionchange","close"]);
    install(IDBTransaction,["abort","complete","error"]);
    install(IDBObjectStore,[]);
    install(IDBKeyRange,[]);
    install(IDBCursor,[]);
    install(IDBCursorWithValue,[]);
    define(globalThis,"indexedDB",{value:expose(IDBFactory,{__proto__:null}),enumerable:true,configurable:true});
})
