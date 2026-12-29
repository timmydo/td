// Private branches over a pull-driven host response. A cursor retains
// only the suffix its branch has yet to consume.
((native,pending,finish,unwatch,readBytes) => {
    "use strict";
    const apply=Reflect.apply, Bad=TypeError, Buffer=ArrayBuffer, Bytes=Uint8Array;
    const length=Object.getOwnPropertyDescriptor(Buffer.prototype,"byteLength").get;
    const set=Bytes.prototype.set, Branches=Set, each=Set.prototype.forEach;
    const add=Set.prototype.add, remove=Set.prototype.delete;
    function node() { return {__proto__:null,bytes:null,next:null}; }
    function attach(s,live,start) {
        s.closed=false;
        s.live=live;
        s.cursor=start;
        s.first=s.last=s.whole=null;
        apply(add,live.branches,[s]);
        live.count++;
    }
    function open(id,entry,s) {
        const live={__proto__:null,id,entry,tail:node(),size:0,count:0,branches:new Branches(),
                    pulling:false,end:false,failed:false,error:null};
        entry.live=live;
        attach(s,live,live.tail);
    }
    function detach(s) {
        const live=s.live;
        if(apply(remove,live.branches,[s])) live.count--;
        s.cursor=null;
        s.live=null;
        if(!live.count && pending[live.id]===live.entry) {
            delete pending[live.id];
            native("fetch",live.id);
        }
    }
    function fork(s,a,b) {
        attach(a,s.live,s.cursor);
        attach(b,s.live,s.cursor);
        detach(s);
    }
    function take(s) {
        const item=s.first;
        s.first=item.next;
        if(!s.first) s.last=null;
        return item;
    }
    function release(s) {
        while(s.first) take(s).reject(new Bad("Reader released"));
    }
    function close(s) {
        detach(s);
        finish(s);
        while(s.first) take(s).resolve({__proto__:null,done:true,value:undefined});
    }
    function error(s,reason) {
        s.failed=true;
        s.error=reason;
        detach(s);
        while(s.first) take(s).reject(reason);
        if(s.whole) {
            s.whole.reject(reason);
            s.whole=null;
        }
        if(s.reader && s.reader.reject) {
            unwatch(s,s.reader);
            s.reader.reject(reason);
            s.reader.resolve=s.reader.reject=null;
        }
    }
    function collect(s) {
        const read=s.whole;
        let value;
        s.whole=null;
        try {
            const bytes=new Buffer(s.live.size), out=new Bytes(bytes);
            let at=0;
            for(let node=s.cursor;node.next;node=node.next) {
                apply(set,out,[new Bytes(node.bytes),at]);
                at+=apply(length,node.bytes,[]);
            }
            value=readBytes(bytes,read.mode,s.data.type);
        } catch(e) {
            close(s);
            read.reject(e);
            return;
        }
        close(s);
        read.resolve(value);
    }

    function drive(s) {
        const live=s.live;
        if(live.failed) return error(s,live.error);
        while(s.first && s.cursor.next) {
            const bytes=s.cursor.bytes;
            const value=new Bytes(apply(length,bytes,[]));
            apply(set,value,[new Bytes(bytes)]);
            s.cursor=s.cursor.next;
            take(s).resolve({__proto__:null,done:false,value});
        }
        if(live.end) {
            if(s.whole) collect(s);
            else if(!s.cursor.next) close(s);
        } else if(!live.pulling && (s.first || s.whole)) {
            live.pulling=true;
            native("fetch",-live.id);
        }
    }
    function read(s,resolve,reject) {
        const next={__proto__:null,resolve,reject,next:null};
        if(s.last) s.last.next=next;
        else s.first=next;
        s.last=next;
        drive(s);
    }
    function consume(s,mode,resolve,reject) {
        s.whole={__proto__:null,mode,resolve,reject};
        drive(s);
    }
    function answer(live,bytes,reason) {
        live.pulling=false;
        if(!bytes) {
            live.failed=true;
            live.error=reason;
        } else {
            const size=apply(length,bytes,[]);
            if(!size) live.end=true;
            else {
                live.tail.bytes=bytes;
                live.tail.next=node();
                live.tail=live.tail.next;
                live.size+=size;
            }
        }
        if(live.failed || live.end) delete pending[live.id];
        apply(each,live.branches,[drive]);
    }
    return {open,fork,answer,read,consume,close,release,error};
})
