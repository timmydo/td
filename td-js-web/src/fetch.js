// Only an explicitly granted session installs this closure.
((native,blobs,events,installXHR,socket,installLive,serializeForm,installHeaders,collect,installFormData) => {
    "use strict";
    const create=Object.create, define=Object.defineProperty, apply=Reflect.apply, keys=Object.keys;
    const Bad=TypeError, Failure=DOMException, make=Promise, parse=JSON.parse;
    const stringify=String, upper=String.prototype.toUpperCase;
    const get=WeakMap.prototype.get, set=WeakMap.prototype.set;
    const controllers=new WeakMap(), signals=new WeakMap(), replies=new WeakMap();
    const streams=new WeakMap(), readers=new WeakMap(), requests=new WeakMap();
    const Buffer=ArrayBuffer, Limit=RangeError, integer=Number.isInteger;
    const Bytes=Uint8Array, min=Math.min, iterate=Symbol.asyncIterator;
    const write=Bytes.prototype.set, length=Object.getOwnPropertyDescriptor(ArrayBuffer.prototype,"byteLength").get;
    const Waiting=Set, add=Set.prototype.add, remove=Set.prototype.delete, each=Set.prototype.forEach;
    const pending=create(null), locked=create(null);
    const pulls=installLive(native,pending,finish,unwatch,readBytes);
    const methods={__proto__:null,GET:0,HEAD:1,POST:2,PUT:3,DELETE:4,PATCH:5,OPTIONS:6};
    function state(table,object) {
        const s=apply(get,table,[object]);
        if(!s) throw new Bad("Illegal invocation");
        return s;
    }
    function string(value) {
        if(typeof value==="symbol") throw new Bad("Expected a string");
        return stringify(value);
    }
    function aborted() {
        return new Failure("Request aborted","AbortError");
    }
    const headers=installHeaders(string,expose);
    const serializeMultipart=installFormData(native,blobs,collect,expose,events);
    const truncate=Math.trunc;
    class AbortSignal {
        static timeout(milliseconds) {
            const delay=truncate(+milliseconds);
            if(!(delay>=0 && delay<=9007199254740991)) throw new Bad("Invalid timeout");
            const controller=new AbortController();
            events.post(()=>apply(abort,controller,[
                new Failure("The operation timed out","TimeoutError")
            ]),delay);
            return state(controllers,controller);
        }
        constructor(){ throw new Bad("Illegal constructor"); }
        get aborted(){ return state(signals,this).aborted; }
        get reason(){ return state(signals,this).reason; }
        throwIfAborted(){
            const s=state(signals,this);
            if(s.aborted) throw s.reason;
        }
    }
    Object.setPrototypeOf(AbortSignal,events.EventTarget);
    Object.setPrototypeOf(AbortSignal.prototype,events.EventTarget.prototype);
    events.handlerProperty(AbortSignal.prototype,AbortSignal,"abort");
    class AbortController {
        constructor() {
            const signal=create(AbortSignal.prototype);
            events.register(signal,null,AbortSignal);
            apply(set,signals,[signal,{aborted:false,reason:undefined,waiting:null}]);
            apply(set,controllers,[this,signal]);
        }
        get signal(){return state(controllers,this);}
        abort(reason=undefined) {
            const signal=state(controllers,this), s=state(signals,signal);
            if(s.aborted) return;
            s.aborted=true;
            s.reason=reason===undefined ? aborted() : reason;
            if(s.waiting) {
                apply(each,s.waiting,[reject=>reject(s.reason)]);
                s.waiting=null;
            }
            const ids=keys(pending);
            for(let i=0;i<ids.length;i++){
                const id=+ids[i], entry=pending[id];
                if(entry && entry.signal===signal){
                    delete pending[id];
                    native("fetch",id);
                    if(entry.live) pulls.answer(entry.live,null,s.reason);
                    else entry.reject(s.reason);
                }
            }
            events.emit(signal,"abort");
        }
    }
    const abort=AbortController.prototype.abort;
    // A stream cursor is private to a response. Only fresh copies
    // of chunks cross into page code, including after clone().
    function response(data,bytes,r=create(Response.prototype),table=replies) {
        const stream=data.empty?null:create(ReadableStream.prototype);
        const s={__proto__:null,data,bytes,stream,reader:null,offset:0,used:false,closed:!data.size};
        apply(set,table,[r,s]);
        if(stream) apply(set,streams,[stream,s]);
        return r;
    }
    function check(s) {
        if(s.failed) throw s.error;
        if(!s.closed && s.data.signal?.aborted) {
            if(s.live) pulls.error(s,s.data.signal.reason);
            s.bytes=undefined;
            throw s.data.signal.reason;
        }
    }
    function unwatch(s,r) {
        const waiting=s.data.signal?.waiting;
        if(waiting && r.reject) apply(remove,waiting,[r.reject]);
    }
    function finish(s) {
        const r=s.reader;
        s.closed=true;
        s.bytes=undefined;
        if(r && r.resolve) {
            unwatch(s,r);
            r.resolve();
            r.resolve=r.reject=null;
        }
    }
    function cancelBody(s) {
        s.used=true;
        check(s);
        if(s.live) pulls.close(s);
        else finish(s);
    }
    function lock(stream) {
        const s=state(streams,stream);
        if(s.reader) throw new Bad("Stream locked");
        return s.reader={__proto__:null,s,closed:null,resolve:null,reject:null};
    }
    function active(r) {
        if(!r.s) throw new Bad("Reader released");
        return r.s;
    }
    function release(r) {
        if(!r.s) return;
        if(r.reject && !r.s.data.signal?.aborted) {
            unwatch(r.s,r);
            r.reject(new Bad("Reader released"));
        } else r.closed=null;
        const s=r.s;
        r.s.reader=null;
        r.s=r.resolve=r.reject=null;
        if(s.live) pulls.release(s);
    }
    function step(s,resolve,reject) {
        // Null-prototype results keep an inherited "then" out of Promise resolution.
        s.used=true;
        check(s);
        if(s.live) return pulls.read(s,resolve,reject);
        if(s.bytes!==undefined) {
            const remaining=s.data.size-s.offset;
            if(remaining>0) {
                const count=min(65536,remaining);
                // Stay in the realm. A host copy would serialize the whole
                // response for each chunk across the process boundary.
                const value=new Bytes(count);
                apply(write,value,[new Bytes(s.bytes,s.offset,count)]);
                s.offset+=count;
                if(count===remaining) finish(s);
                return resolve({__proto__:null,value,done:false});
            }
            finish(s);
        }
        resolve({__proto__:null,value:undefined,done:true});
    }
    class ReadableStreamDefaultReader {
        constructor(stream){ apply(set,readers,[this,lock(stream)]); }
        read(){ return new make((resolve,reject)=>step(active(state(readers,this)),resolve,reject)); }
        cancel(){ return new make(resolve=>resolve(cancelBody(active(state(readers,this))))); }
        releaseLock(){ release(state(readers,this)); }
        get closed(){
            const r=apply(get,readers,[this]);
            if(!r) return new make(()=>{ throw new Bad("Illegal invocation"); });
            if(!r.closed) r.closed=new make((resolve,reject)=>{
                const s=active(r);
                check(s);
                if(s.closed) return resolve();
                const signal=s.data.signal;
                if(signal) {
                    if(!signal.waiting) signal.waiting=new Waiting();
                    apply(add,signal.waiting,[reject]);
                }
                r.resolve=resolve;
                r.reject=reject;
            });
            return r.closed;
        }
    }
    function checkOptions(stream,options) {
        state(streams,stream);
        if(options!=null && typeof options!=="object" && typeof options!=="function")
            throw new Bad("Invalid stream options");
    }
    function values(stream,options){
        checkOptions(stream,options);
        const keep=!!options?.preventCancel, r=lock(stream);
        return {
            next(){ return new make((resolve,reject)=>{
                if(!r.s) return resolve({__proto__:null,value:undefined,done:true});
                const failed=error=>{release(r);reject(error);};
                try { step(r.s,item=>{if(item.done) release(r);resolve(item);},failed); }
                catch(e){failed(e);}
            }); },
            return(value){ return new make(resolve=>{
                try { if(r.s && !keep) cancelBody(r.s); }
                finally { release(r); }
                resolve({__proto__:null,value,done:true});
            }); },
            [iterate](){return this;}
        };
    }
    class ReadableStream {
        constructor(){ throw new Bad("Illegal constructor"); }
        get locked(){ return !!state(streams,this).reader; }
        getReader(options=undefined){
            checkOptions(this,options);
            if(options?.mode!==undefined) throw new Bad("Unsupported reader mode");
            return new ReadableStreamDefaultReader(this);
        }
        cancel(){ return new make(resolve=>{
            const s=state(streams,this);
            if(s.reader) throw new Bad("Stream locked");
            resolve(cancelBody(s));
        }); }
        values(options=undefined){return values(this,options);}
    }
    define(ReadableStream.prototype,iterate,{value:ReadableStream.prototype.values,writable:true,configurable:true});
    function readBytes(bytes,mode,type=undefined) {
        return mode==="json" ? parse(blobs.readBytes(bytes,"text")) : blobs.readBytes(bytes,mode,type);
    }
    function consume(object,mode,table=replies) {
        return new make((resolve,reject)=>{
            const s=state(table,object);
            if(s.used || s.reader) throw new Bad("Body already used");
            const bytes=s.bytes===undefined?new Buffer(0):s.bytes;
            if(!s.data.empty) {
                s.used=true;
                s.reader=locked;
                check(s);
                if(s.live) return pulls.consume(s,mode,resolve,reject);
                s.closed=true;
                s.bytes=undefined;
            }
            resolve(readBytes(bytes,mode,mode==="blob"?headers.lookup(s.data.headers,"content-type")??"":undefined));
        });
    }
    function clone(object,table,prototype) {
        const s=state(table,object);
        if(s.used || s.reader) throw new Bad("Body already used");
        if(s.failed) throw new Bad("Body failed");
        const data=create(null), names=keys(s.data);
        for(let i=0;i<names.length;i++)data[names[i]]=s.data[names[i]];
        data.headers=headers.copy(s.data.headers);
        const other=response(data,s.bytes,create(prototype),table);
        // Lock the old stream and fork its private snapshot.
        if(s.stream) {
            response(s.data,s.bytes,object,table);
            if(s.live) pulls.fork(s,state(table,object),state(table,other));
            s.reader=locked;
            s.bytes=undefined;
        }
        return other;
    }
    function form(body,limit) {
        const parts=serializeMultipart(body,limit);
        if(parts)return parts;
        const text=serializeForm(body,limit);
        const bytes=native("blob","encode",text,0,limit);
        return {bytes,size:apply(length,bytes,[]),type:"application/x-www-form-urlencoded;charset=UTF-8"};
    }
    function snapshot(body,limit) {
        if(body==null) return {bytes:new Buffer(0),size:0,type:""};
        if(typeof body==="string") {
            if(body.length>limit) throw new Bad("Invalid body");
            const bytes=native("blob","encode",body,0,limit);
            return {bytes,size:apply(length,bytes,[]),type:"text/plain;charset=UTF-8"};
        }
        const blob=blobs.lookup(body);
        if(blob) {
            if(blob.size>limit || blob.type.length>2048) throw new Bad("Invalid body");
            return blob;
        }
        const size=native("blob","size",body);
        if(size===null) return form(body,limit);
        if(size>limit) throw new Bad("Invalid body");
        return {bytes:native("blob","copy",body,0,size),size,type:""};
    }
    function optionsOf(init) {
        if(init==null) return create(null);
        if(typeof init!=="object" && typeof init!=="function") throw new Bad("Invalid options");
        return init;
    }
    class Request {
        constructor(input,init=undefined){request(arguments.length,input,init,null,this);}
        get url(){return state(requests,this).data.url;}
        get headers(){return state(requests,this).data.headers;}
        get method(){return state(requests,this).data.verb;}
        get mode(){return state(requests,this).data.mode;}
        get credentials(){return state(requests,this).data.credentials;}
        get redirect(){return state(requests,this).data.redirect;}
        get signal(){return state(requests,this).data.controller;}
        get body(){return state(requests,this).stream;}
        get bodyUsed(){return state(requests,this).used;}
        clone(){return clone(this,requests,Request.prototype);}
        text(){return consume(this,"text",requests);}
        json(){return consume(this,"json",requests);}
        arrayBuffer(){return consume(this,"buffer",requests);}
        bytes(){return consume(this,"bytes",requests);}
        blob(){return consume(this,"blob",requests);}
    }
    class Response {
        constructor(body=null,init=undefined) {
            const options=optionsOf(init), code=options.status, status=code===undefined?200:+code;
            const label=options.statusText, statusText=label===undefined?"":string(label);
            const initHeaders=options.headers;
            if(!integer(status)||status<200||status>599) throw new Limit("Invalid response status");
            if(statusText.length>2048) throw new Bad("Invalid status text");
            for(let i=0;i<statusText.length;i++) {
                const c=statusText[i];
                if((c<" " && c!=="\t") || c==="\x7f" || c>"\xff") throw new Bad("Invalid status text");
            }
            if(body!=null && (status===204 || status===205 || status===304)) throw new Bad("Invalid body");
            const value=snapshot(body,4194304);
            const fields=headers.make("response",initHeaders,value.type);
            response({__proto__:null,status,statusText,url:"",redirected:false,headers:fields,
                      empty:body==null,size:value.size},value.bytes,this);
        }
        get statusText(){return state(replies,this).data.statusText;}
        get headers(){return state(replies,this).data.headers;}
        get url(){return state(replies,this).data.url;}
        get status(){return state(replies,this).data.status;}
        get ok(){
            const status=state(replies,this).data.status;
            return status>=200 && status<=299;
        }
        get redirected(){return state(replies,this).data.redirected;}
        get body(){return state(replies,this).stream;}
        get bodyUsed(){return state(replies,this).used;}
        clone(){return clone(this,replies,Response.prototype);}
        text(){return consume(this,"text");}
        json(){return consume(this,"json");}
        arrayBuffer(){return consume(this,"buffer");}
        bytes(){return consume(this,"bytes");}
        blob(){return consume(this,"blob");}
    }
    const fetch={
        fetch(input,init=undefined) {
            return new make((resolve,reject)=>{
                request(arguments.length,input,init,{__proto__:null,resolve,reject});
            });
        }
    }.fetch;
    function methodId(verb) {
        if(verb.length>7) throw new Bad("Unsupported method");
        for(let i=0;i<verb.length;i++) if(verb[i]>"z") throw new Bad("Unsupported method");
        const method=methods[apply(upper,verb,[])];
        if(method===undefined || (method===5 && verb!=="PATCH"))
            throw new Bad("Unsupported method");
        return method;
    }
    function request(count,input,init,entry,target=undefined) {
        if(count===0) throw new Bad("Missing URL");
        const options=optionsOf(init), old=apply(get,requests,[input])?.data;
        let url=old?old.url:string(input);
        if(url.length>maxAddress) throw new Bad("Fetch failed");
        if(target && !old) {
            const base=native("documentURL");
            url=base===null?native("url","parse",url):native("url","join",url,base);
            if(url===null || url.length>maxAddress) throw new Bad("Invalid URL");
        }
        const option=options.method, verb=option===undefined ? (old?old.verb:"GET") : string(option);
        const method=methodId(verb);
        let c=options.credentials, mode=options.mode, redirects=options.redirect;
        if(old) {
            if(c===undefined) c=old.credentials;
            if(mode===undefined) mode=old.mode;
            if(redirects===undefined) redirects=old.redirect;
        }
        if((c!==undefined && c!=="omit" && c!=="same-origin" && c!=="include") ||
           (mode!==undefined && mode!=="same-origin" && mode!=="cors") ||
           (redirects!==undefined && redirects!=="error" && redirects!=="follow") ||
           options.integrity!==undefined)
            throw new Bad("Unsupported fetch option");
        const supplied=options.headers;
        const fields=headers.make("request",supplied===undefined && old?old.headers:supplied);
        let body=options.body, type="", kind=0;
        const provided=options.signal;
        let signal=provided===undefined && old?old.controller:provided;
        if(target && signal==null) signal=apply(get,controllers,[new AbortController()]);
        const abort=signal==null?null:state(signals,signal);
        const source=old && state(requests,input);
        const transfer=source && body==null && !old.empty;
        if((transfer || body!=null) && method<=1) throw new Bad("Invalid body");
        if(transfer) {
            if(source.used || source.reader) throw new Bad("Body already used");
            kind=3;
            type=old.type;
            body=source.bytes;
        }
        if(target) {
            const value=transfer?{bytes:body,size:old.size,type}:snapshot(body,1048576);
            if(!transfer && value.type && headers.lookup(fields,"content-type")===null)
                headers.append(fields,"content-type",value.type);
            response({__proto__:null,url,verb:apply(upper,verb,[]),headers:fields,credentials:c||"same-origin",
                redirect:redirects||"follow",mode:mode||"cors",signal:null,controller:signal,
                empty:body==null,size:value.size,type:value.type},value.bytes,target,requests);
            if(transfer) transferBody(source);
            return;
        }
        if(body!=null && !transfer) {
            if(typeof body==="string") {
                kind=1;
                if(body.length>1048576) throw new Bad("Invalid body");
            } else {
                kind=2;
                const blob=blobs.lookup(body);
                if(blob) {
                    kind=3;
                    body=blob.bytes;
                    type=blob.type;
                    if(type.length>2048) throw new Bad("Invalid type");
                }
            }
        }
        // A signal getter may have detached the source. Validate the
        // final visible range before honoring a prior abort.
        if(kind>=2) {
            const size=native("blob","size",body);
            if(size===null && kind===2) {
                const value=form(body,1048576);
                body=value.bytes;
                type=value.type;
                kind=3;
            } else if(size===null || size>1048576) throw new Bad("Invalid body");
        }
        if(transfer) transferBody(source);
        if(abort && abort.aborted) throw abort.reason;
        const flags=(c==="omit"?1:0)+(mode==="same-origin"?2:0)+(redirects==="error"?4:0)+(kind<<3)+(method===0 && !entry.done?32:0);
        const id=native("fetch",0,method,flags,url,body,transfer && headers.lookup(fields,"content-type")===null?"":type,headers.encode(fields));
        if(id===null) throw new Bad("Fetch failed");
        entry.signal=signal;
        pending[id]=entry;
        return id;
    }
    function transferBody(s) {
        s.used=true;
        s.reader=locked;
        s.closed=true;
        s.bytes=undefined;
    }
    function cancel(id,entry) {
        if(pending[id]===entry) {
            delete pending[id];
            native("fetch",id);
        }
    }
    function expose(name,value){
        define(globalThis,name,{value,writable:true,configurable:true});
    }
    expose("fetch",fetch);
    expose("AbortController",AbortController);
    expose("AbortSignal",AbortSignal);
    expose("Request",Request);
    expose("Response",Response);
    expose("ReadableStream",ReadableStream);
    expose("ReadableStreamDefaultReader",ReadableStreamDefaultReader);
    installXHR(events,blobs,request,cancel,methodId,string,expose,headers);
    const answer=(id,status,url,bytes,flags,raw)=>{
        const entry=pending[id];
        if(entry.live) return pulls.answer(entry.live,status>0?bytes:null,status<0?aborted():new Bad("Fetch failed"));
        if(!(flags&4)) delete pending[id];
        const fields=status>0?headers.receive(raw):null;
        if(entry.done) return entry.done(status,url,bytes,fields);
        if(status<=0) entry.reject(status<0 ? aborted() : new Bad("Fetch failed"));
        else {
            const result=response({__proto__:null,status,statusText:"",url,redirected:!!(flags&1),empty:!!(flags&2),
                                     headers:fields,type:headers.lookup(fields,"content-type")??"",
                                     signal:entry.signal?state(signals,entry.signal):null,
                                     size:apply(length,bytes,[])},bytes);
            if(flags&4) pulls.open(id,entry,state(replies,result));
            entry.resolve(result);
        }
    };
    return {__proto__:null,fetch:answer,socket:socket && socket(native,events,blobs,string,expose)};
})
