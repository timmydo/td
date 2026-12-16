// Only an explicitly granted session installs this closure.
((native,blobs,events,installXHR,socket) => {
    "use strict";
    const create=Object.create, define=Object.defineProperty, apply=Reflect.apply, keys=Object.keys;
    const Bad=TypeError, Failure=Error, make=Promise, parse=JSON.parse;
    const stringify=String, upper=String.prototype.toUpperCase;
    const get=WeakMap.prototype.get, set=WeakMap.prototype.set;
    const controllers=new WeakMap(), signals=new WeakMap(), replies=new WeakMap();
    const pending=create(null);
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
        const e=new Failure("Request aborted");
        define(e,"name",{__proto__:null,value:"AbortError",configurable:true});
        return e;
    }
    class AbortSignal {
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
            apply(set,signals,[signal,{aborted:false,reason:undefined}]);
            apply(set,controllers,[this,signal]);
        }
        get signal(){return state(controllers,this);}
        abort(reason=undefined) {
            const signal=state(controllers,this), s=state(signals,signal);
            if(s.aborted) return;
            s.aborted=true;
            s.reason=reason===undefined ? aborted() : reason;
            const ids=keys(pending);
            for(let i=0;i<ids.length;i++){
                const id=+ids[i], entry=pending[id];
                if(entry && entry.signal===signal){
                    delete pending[id];
                    native("fetch",id);
                    entry.reject(s.reason);
                }
            }
            events.emit(signal,"abort");
        }
    }
    function response(data,bytes) {
        const r=create(Response.prototype);
        apply(set,replies,[r,{data,bytes,used:false}]);
        return r;
    }
    function consume(object,mode) {
        return new make(resolve=>{
            const s=state(replies,object);
            if(s.used) throw new Bad("Body already used");
            const bytes=s.bytes;
            if(!s.data.empty) {
                s.used=true;
                s.bytes=undefined;
            }
            resolve(mode==="json" ? parse(blobs.readBytes(bytes,"text")) : blobs.readBytes(bytes,mode));
        });
    }
    class Response {
        constructor(){ throw new Bad("Illegal constructor"); }
        get url(){return state(replies,this).data.url;}
        get status(){return state(replies,this).data.status;}
        get ok(){
            const status=state(replies,this).data.status;
            return status>=200 && status<=299;
        }
        get redirected(){return state(replies,this).data.redirected;}
        get bodyUsed(){return state(replies,this).used;}
        clone(){
            const s=state(replies,this);
            if(s.used) throw new Bad("Body already used");
            return response(s.data,s.bytes);
        }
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
    function request(count,input,init,entry) {
        if(count===0) throw new Bad("Missing URL");
        if(init!=null && typeof init!=="object" && typeof init!=="function")
            throw new Bad("Invalid fetch options");
        const url=string(input), options=init==null ? create(null) : init;
        const option=options.method, verb=option===undefined ? "GET" : string(option);
        // Check lengths before any operation that can flatten a rope.
        if(url.length>2048) throw new Bad("Fetch failed");
        const method=methodId(verb);
        const c=options.credentials, mode=options.mode, redirects=options.redirect;
        if((c!==undefined && c!=="omit" && c!=="same-origin" && c!=="include") ||
           (mode!==undefined && mode!=="same-origin" && mode!=="cors") ||
           (redirects!==undefined && redirects!=="error" && redirects!=="follow") ||
           options.headers!==undefined || options.integrity!==undefined)
            throw new Bad("Unsupported fetch option");
        let body=options.body, type="", kind=0;
        if(body!=null) {
            if(method<=1) throw new Bad("Invalid body");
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
        const signal=options.signal;
        const abort=signal==null ? null : state(signals,signal);
        // A signal getter may have detached the source. Validate the
        // final visible range before honoring a prior abort.
        if(kind>=2) {
            const size=native("blob","size",body);
            if(size===null || size>1048576) throw new Bad("Invalid body");
        }
        if(abort && abort.aborted) throw abort.reason;
        const flags=(c==="omit"?1:0)+(mode==="same-origin"?2:0)+(redirects==="error"?4:0)+(kind<<3);
        const id=native("fetch",0,method,flags,url,body,type);
        if(id===null) throw new Bad("Fetch failed");
        entry.signal=signal;
        pending[id]=entry;
        return id;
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
    expose("Response",Response);
    installXHR(events,blobs,request,cancel,methodId,string,expose);
    const answer=(id,status,url,bytes,flags)=>{
        const entry=pending[id];
        delete pending[id];
        if(entry.done) return entry.done(status,url,bytes);
        if(status<=0) entry.reject(status<0 ? aborted() : new Bad("Fetch failed"));
        else entry.resolve(response({status,url,redirected:!!(flags&1),empty:!!(flags&2)},bytes));
    };
    return {__proto__:null,fetch:answer,socket:socket && socket(native,events,blobs,string,expose)};
})
