// Only an explicitly granted session installs this closure.
((native) => {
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
    class AbortController {
        constructor() {
            const signal=create(AbortSignal.prototype);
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
        }
    }
    function response(data,text) {
        const r=create(Response.prototype);
        apply(set,replies,[r,{data,text,used:false}]);
        return r;
    }
    function consume(object,json) {
        return new make(resolve=>{
            const s=state(replies,object);
            if(s.used) throw new Bad("Body already used");
            const text=s.text;
            if(!s.data.empty) {
                s.used=true;
                s.text="";
            }
            resolve(json ? parse(text) : text);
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
            return response(s.data,s.text);
        }
        text(){return consume(this,false);}
        json(){return consume(this,true);}
    }
    const fetch={
        fetch(input,init=undefined) {
            return request(arguments.length,input,init);
        }
    }.fetch;
    const request=(count,input,init)=>new make((resolve,reject)=>{
        if(count===0) throw new Bad("Missing URL");
        if(init!=null && typeof init!=="object" && typeof init!=="function")
            throw new Bad("Invalid fetch options");
        const url=string(input), options=init==null ? create(null) : init;
        const option=options.method, verb=option===undefined ? "GET" : string(option);
        // Check lengths before any operation that can flatten a rope.
        if(url.length>2048 || verb.length>7) throw new Bad("Fetch failed");
        for(let i=0;i<verb.length;i++) if(verb[i]>"z") throw new Bad("Unsupported method");
        const method=methods[apply(upper,verb,[])];
        const c=options.credentials, mode=options.mode, redirects=options.redirect;
        if(method===undefined || (method===5 && verb!=="PATCH") ||
           (c!==undefined && c!=="omit" && c!=="same-origin" && c!=="include") ||
           (mode!==undefined && mode!=="same-origin" && mode!=="cors") ||
           (redirects!==undefined && redirects!=="error" && redirects!=="follow") ||
           options.headers!==undefined || options.integrity!==undefined)
            throw new Bad("Unsupported fetch option");
        const body=options.body;
        if(body!=null && (method<=1 || typeof body!=="string" || body.length>1048576))
            throw new Bad("Invalid body");
        const signal=options.signal;
        if(signal!=null) {
            const s=state(signals,signal);
            if(s.aborted) throw s.reason;
        }
        const flags=(c==="omit"?1:0)+(mode==="same-origin"?2:0)+(redirects==="error"?4:0)+(body!=null?8:0);
        const id=native("fetch",0,method,flags,url,body);
        if(id===null) throw new Bad("Fetch failed");
        pending[id]={resolve,reject,signal};
    });
    function expose(name,value){
        define(globalThis,name,{value,writable:true,configurable:true});
    }
    expose("fetch",fetch);
    expose("AbortController",AbortController);
    expose("AbortSignal",AbortSignal);
    expose("Response",Response);
    return (id,status,url,text,flags)=>{
        const entry=pending[id];
        delete pending[id];
        if(status<=0) entry.reject(status<0 ? aborted() : new Bad("Fetch failed"));
        else entry.resolve(response({status,url,redirected:!!(flags&1),empty:!!(flags&2)},text));
    };
})
