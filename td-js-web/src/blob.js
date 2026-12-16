// Only this closure holds the backing buffers. Reads give page code
// a new byte copy. File names and times are plain metadata.
((native) => {
    "use strict";
    const apply=Reflect.apply, define=Object.defineProperty, create=Object.create;
    const setProto=Object.setPrototypeOf, state=new WeakMap();
    const get=WeakMap.prototype.get, put=WeakMap.prototype.set;
    const Buffer=ArrayBuffer, Bytes=Uint8Array, write=Bytes.prototype.set;
    const stringify=String, well=String.prototype.toWellFormed;
    const code=String.prototype.charCodeAt, lower=String.prototype.toLowerCase;
    const Bad=TypeError, Limit=RangeError, make=Promise, now=Date.now;
    const floor=Math.floor, round=Math.round, trunc=Math.trunc, min=Math.min, max=Math.max;
    const limit=native("blob","limit");
    function data(object,file=false) {
        const s=apply(get,state,[object]);
        if(!s || (file && s.name===undefined)) throw new Bad("Illegal invocation");
        return s;
    }
    function string(value) {
        if(typeof value==="symbol") throw new Bad("Expected a string");
        const text=stringify(value);
        if(text.length>limit) throw new Limit("Blob input too large");
        return text;
    }
    function mime(value) {
        if(value===undefined) return "";
        const text=string(value);
        const index=[0];
        for(let i=0;i<text.length;i++) {
            index[0]=i;
            const n=apply(code,text,index);
            if(n<32 || n>126) return "";
        }
        return apply(lower,text,[]);
    }
    function object(v) {return v!==null && (typeof v==="object" || typeof v==="function");}
    function modified(value) {
        if(value===undefined) return now();
        const n=trunc(+value) % 18446744073709551616;
        if(n>=9223372036854775808) return n-18446744073709551616;
        if(n< -9223372036854775808) return n+18446744073709551616;
        return n || 0;
    }
    function init(target,parts,options,file,name) {
        const list=setProto([],null);
        // Convert the sequence and dictionary before snapshotting sources:
        // option getters can still change or detach earlier views.
        if(file || parts!==undefined) {
            if(!object(parts)) throw new Bad("Expected a sequence");
            for(const part of parts) {
                const other=apply(get,state,[part]);
                if(other) list[list.length]={bytes:other.bytes,shared:true};
                else if(native("blob","size",part)!==null) list[list.length]={bytes:part,shared:false};
                else list[list.length]={bytes:string(part),shared:false};
            }
        }
        if(file) name=apply(well,string(name),[]);
        if(options==null) options=create(null);
        if(!object(options)) throw new Bad("Expected options");
        const raw=options.endings, endings=raw===undefined?"transparent":string(raw);
        if(endings!=="transparent" && endings!=="native") throw new Bad("Invalid line endings");
        const type=mime(options.type), time=file?modified(options.lastModified):undefined;
        let size=0;
        for(let i=0;i<list.length;i++) {
            const entry=list[i], value=entry.bytes;
            if(typeof value==="string") {
                entry.bytes=native("blob","encode",value,endings==="native"?1:0,limit-size);
            } else if(!entry.shared) {
                const n=native("blob","size",value);
                if(n>limit-size) throw new Limit("Blob too large");
                entry.bytes=native("blob","copy",value,0,n);
            }
            size+=native("blob","size",entry.bytes);
            if(size>limit) throw new Limit("Blob too large");
        }
        let bytes;
        if(list.length===1) bytes=list[0].bytes;
        else {
            bytes=new Buffer(size);
            const view=new Bytes(bytes);
            let offset=0;
            for(let i=0;i<list.length;i++) {
                const source=list[i].bytes;
                apply(write,view,[new Bytes(source),offset]);
                offset+=native("blob","size",source);
            }
        }
        apply(put,state,[target,{bytes,size,type,name,time}]);
    }
    function relative(value,size) {
        const n=+value;
        if(!n) return 0;
        const lo=floor(n), i=n-lo===0.5 && lo%2===0?lo:round(n);
        return i<0?max(size+i,0):min(i,size);
    }
    function wrap(bytes,size,type) {
        const result=create(Blob.prototype);
        apply(put,state,[result,{bytes,size,type,name:undefined,time:undefined}]);
        return result;
    }
    function readBytes(bytes,mode) {
        if(mode==="text") return native("blob","text",bytes);
        const size=native("blob","size",bytes);
        if(mode==="blob") return wrap(bytes,size,"");
        const copy=native("blob","copy",bytes,0,size);
        return mode==="bytes"?new Bytes(copy):copy;
    }
    function read(object,mode) {
        return new make(resolve=>resolve(readBytes(data(object).bytes,mode)));
    }
    class Blob {
        constructor(parts=undefined,options=undefined){init(this,parts,options,false);}
        get size(){return data(this).size;}
        get type(){return data(this).type;}
        slice(start=0,end=undefined,contentType="") {
            const s=data(this), a=relative(start,s.size);
            const b=end===undefined?s.size:relative(end,s.size);
            const type=mime(contentType), size=max(b-a,0);
            return wrap(native("blob","copy",s.bytes,a,size),size,type);
        }
        text(){return read(this,"text");}
        arrayBuffer(){return read(this,"buffer");}
        bytes(){return read(this,"bytes");}
    }
    class File {
        constructor(parts,name,options=undefined) {
            if(arguments.length<2) throw new Bad("Missing file arguments");
            init(this,parts,options,true,name);
        }
        get name(){return data(this,true).name;}
        get lastModified(){return data(this,true).time;}
    }
    setProto(File,Blob);
    setProto(File.prototype,Blob.prototype);
    for(const type of [Blob,File]) {
        const proto=type.prototype;
        for(const name of Object.getOwnPropertyNames(proto)) {
            if(name!=="constructor") define(proto,name,{enumerable:true});
        }
        define(proto,Symbol.toStringTag,{value:type.name,configurable:true});
        define(globalThis,type.name,{value:type,writable:true,configurable:true});
    }
    // Only the trusted Fetch installer receives the private operations.
    return {readBytes,lookup(value){return apply(get,state,[value]);}};
})
