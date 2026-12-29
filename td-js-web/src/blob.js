// Only this closure holds the backing buffers. Reads give page code
// a new byte copy. File names and times are plain metadata.
((native,events) => {
    "use strict";
    const apply=Reflect.apply, define=Object.defineProperty, create=Object.create;
    const setProto=Object.setPrototypeOf, state=new WeakMap();
    const get=WeakMap.prototype.get, put=WeakMap.prototype.set;
    const Buffer=ArrayBuffer, Bytes=Uint8Array, write=Bytes.prototype.set;
    const stringify=String, well=String.prototype.toWellFormed;
    const code=String.prototype.charCodeAt, lower=String.prototype.toLowerCase;
    const Bad=TypeError, Failure=DOMException, Limit=RangeError, make=Promise, now=Date.now;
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
    function convert(op,value,count) {
        if(!count) throw new Bad("Missing input");
        const result=native("blob",op,string(value));
        if(result!==null)return result;
        throw new Failure("Invalid binary string","InvalidCharacterError");
    }
    const binary={
        atob(data){return convert("atob",data,arguments.length);},
        btoa(data){return convert("btoa",data,arguments.length);}
    };
    for(const name of ["atob","btoa"])
        define(globalThis,name,{value:binary[name],writable:true,configurable:true,enumerable:true});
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
    function readBytes(bytes,mode,type="") {
        if(mode==="text") return native("blob","text",bytes);
        const size=native("blob","size",bytes);
        if(mode==="blob") return wrap(bytes,size,mime(type));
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
    function file(bytes,size,type,name,time){
        const result=create(File.prototype);
        apply(put,state,[result,{__proto__:null,bytes,size,type,name,time}]);
        return result;
    }
    function asFile(object,name){
        const b=data(object);
        if(name===undefined && b.name!==undefined)return object;
        return file(b.bytes,b.size,b.type,name??"blob",b.time??now());
    }
    function emptyFile(){
        return file(new Buffer(0),0,"application/octet-stream","",0);
    }
    const readers=new WeakMap();
    function reader(object) {
        const s=apply(get,readers,[object]);
        if(!s) throw new Bad("Illegal invocation");
        return s;
    }
    function initReader(object,ready,total) {
        const s={__proto__:null,ready,total,loaded:0,result:null,error:null,job:null};
        apply(put,readers,[object,s]);
        return s;
    }
    const finite=Number.isFinite;
    const protoOf=Object.getPrototypeOf, plain=Object.prototype;
    function amount(value) {
        const n=value===undefined?0:+value;
        if(!finite(n)) throw new Bad("Invalid event progress");
        return n;
    }
    class ProgressEvent {
        constructor(type,options=undefined) {
            if(!arguments.length) throw new Bad("Missing event type");
            if(options==null) options=create(null);
            const e=new events.Event(type,options);
            // Reuse the prototype already resolved for this receiver.
            const proto=protoOf(this);
            setProto(e,proto===plain?ProgressEvent.prototype:proto);
            events.constant(e,"lengthComputable",!!options.lengthComputable);
            events.constant(e,"loaded",amount(options.loaded));
            events.constant(e,"total",amount(options.total));
            return e;
        }
    }
    setProto(ProgressEvent,events.Event);
    setProto(ProgressEvent.prototype,events.Event.prototype);
    function report(object,s,type) {
        const e=new ProgressEvent(type,{
            __proto__:null,lengthComputable:s.total>0,loaded:s.loaded,total:s.total
        });
        events.dispatch(object,e,true);
        return reader(object)===s && s.ready===1;
    }
    function finish(object,s,type) {
        s.ready=2;
        if(type!=="load") s.loaded=s.total=0;
        report(object,s,type);
        // A handler can start a new read on the same target.
        if(reader(object)===s) report(object,s,"loadend");
    }
    function complete(object,s,b,mode) {
        s.job=null;
        s.loaded=b.size;
        if(b.size && !report(object,s,"progress")) return;
        try {
            if(mode==="url") s.result="data:"+(b.type||"application/octet-stream")+
                ";base64,"+native("blob","base64",b.bytes);
            else if(mode==="binary") s.result=native("blob","binary",b.bytes);
            else s.result=readBytes(b.bytes,mode);
        } catch(e) {
            s.error=e;
            finish(object,s,"error");
            return;
        }
        finish(object,s,"load");
    }
    function start(object,blob,mode,label) {
        reader(object);
        const b=data(blob);
        if(label!==undefined) string(label);
        if(reader(object).ready===1) {
            throw new Failure("Read in progress","InvalidStateError");
        }
        const s=initReader(object,1,b.size);
        s.job=events.post(()=>{
            s.job=null;
            if(report(object,s,"loadstart"))
                s.job=events.post(()=>complete(object,s,b,mode));
        });
    }
    class FileReader {
        constructor() {
            events.register(this,null,FileReader);
            initReader(this,0,0);
        }
        get readyState(){return reader(this).ready;}
        get result(){return reader(this).result;}
        get error(){return reader(this).error;}
        readAsText(blob,label=undefined){start(this,blob,"text",label);}
        readAsArrayBuffer(blob){start(this,blob,"buffer");}
        readAsDataURL(blob){start(this,blob,"url");}
        readAsBinaryString(blob){start(this,blob,"binary");}
        abort() {
            const s=reader(this);
            s.result=null;
            if(s.ready!==1) return;
            if(s.job) events.unlink(s.job);
            s.job=null;
            finish(this,s,"abort");
        }
    }
    setProto(FileReader,events.EventTarget);
    setProto(FileReader.prototype,events.EventTarget.prototype);
    for(const type of [FileReader,FileReader.prototype]) {
        events.constant(type,"EMPTY",0);
        events.constant(type,"LOADING",1);
        events.constant(type,"DONE",2);
    }
    for(const name of ["loadstart","progress","load","error","abort","loadend"])
        events.handlerProperty(FileReader.prototype,FileReader,name);
    for(const type of [Blob,File,ProgressEvent,FileReader]) {
        const proto=type.prototype;
        for(const name of Object.getOwnPropertyNames(proto)) {
            if(name!=="constructor") define(proto,name,{enumerable:true});
        }
        define(proto,Symbol.toStringTag,{value:type.name,configurable:true});
        define(globalThis,type.name,{value:type,writable:true,configurable:true});
    }
    // Only the trusted Fetch installer receives the private operations.
    return {__proto__:null,readBytes,asFile,emptyFile,lookup(value){return apply(get,state,[value]);}};
})
