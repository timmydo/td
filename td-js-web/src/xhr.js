// A whole-response event adapter over the existing Fetch tickets.
((events,blobs,request,cancel,methodId,string,expose,headers)=>{
    "use strict";
    const calls=new WeakMap(), get=WeakMap.prototype.get, set=WeakMap.prototype.set;
    const apply=Reflect.apply, parse=JSON.parse;
    const Bad=TypeError, Failure=DOMException;
    const upper=String.prototype.toUpperCase, exec=RegExp.prototype.exec;
    const nonToken=/[^!#$%&'*+.^_`|~0-9a-zA-Z-]/;
    function state(object) {
        const s=apply(get,calls,[object]);
        if(!s) throw new Bad("Illegal invocation");
        return s;
    }
    function invalid() {
        throw new Failure("Invalid request state","InvalidStateError");
    }
    function init(object,ready,method,url,type) {
        const s={__proto__:null,object,ready,method,url,type,id:null,sent:false,
                 status:0,finalURL:"",body:null,text:"",done:null,
                 fields:headers.make("request"),received:null};
        apply(set,calls,[object,s]);
        return s;
    }
    function change(s,ready) {
        s.ready=ready;
        events.emit(s.object,"readystatechange");
        return state(s.object)===s && s.ready===ready;
    }
    function finish(s,event) {
        s.sent=false;
        if(!change(s,4)) return;
        events.emit(s.object,event);
        if(state(s.object)===s && s.ready===4) events.emit(s.object,"loadend");
    }
    function stop(s) {
        if(s.sent) cancel(s.id,s);
    }
    function complete(s,status,url,bytes,fields) {
        if(status<=0) return finish(s,status<0?"abort":"error");
        s.status=status;
        s.finalURL=url;
        s.received=fields;
        if(!change(s,2)) return;
        if(s.type==="arraybuffer") s.body=bytes;
        else if(s.type==="blob") s.body=blobs.readBytes(bytes,"blob",headers.lookup(fields,"content-type")??"");
        else {
            const text=blobs.readBytes(bytes,"text");
            if(s.type==="json") {
                try{s.body=parse(text);}catch{}
            } else s.text=text;
        }
        if(change(s,3)) finish(s,"load");
    }
    class XMLHttpRequest {
        constructor() {
            events.register(this,null,XMLHttpRequest);
            init(this,0,null,null,"");
        }
        get readyState(){return state(this).ready;}
        get status(){return state(this).status;}
        get responseURL(){return state(this).finalURL;}
        get responseType(){return state(this).type;}
        set responseType(value) {
            state(this);
            const type=string(value), s=state(this);
            if(type!=="" && type!=="text" && type!=="json" && type!=="arraybuffer" && type!=="blob")
                return;
            if(s.ready>=3) invalid();
            s.type=type;
        }
        get response() {
            const s=state(this);
            if(!s.type || s.type==="text") return s.text;
            return s.ready===4?s.body:null;
        }
        get responseText() {
            const s=state(this);
            if(s.type && s.type!=="text") invalid();
            return s.text;
        }
        open(method,url,async=true,user=null,password=null) {
            state(this);
            if(arguments.length<2 || user!=null || password!=null)
                throw new Bad("Expected method and URL");
            const verb=string(method);
            for(let i=0;i<verb.length;i++)if(verb[i]>"\xff")throw new Bad("Expected byte string");
            const ref=string(url);
            if(!verb || apply(exec,nonToken,[verb]))throw new Failure("Invalid method","SyntaxError");
            const normalized=verb.length<=7?apply(upper,verb,[]):"";
            if(normalized==="TRACE"||normalized==="TRACK"||normalized==="CONNECT")
                throw new Failure("Forbidden method","SecurityError");
            methodId(verb);
            if(ref.length>maxAddress)throw new Failure("URL length limit","SyntaxError");
            if(!async)throw new Failure("Expected asynchronous request","InvalidAccessError");
            const old=state(this);
            stop(old);
            const s=init(this,1,verb,ref,old.type);
            if(old.ready!==1) change(s,1);
        }
        setRequestHeader(name,value) {
            state(this);
            if(arguments.length<2)throw new Bad("Missing header");
            const k=string(name),v=string(value),s=state(this);
            if(s.ready!==1 || s.sent)invalid();
            try { headers.append(s.fields,k,v); }
            catch { throw new Failure("Invalid header","SyntaxError"); }
        }
        getResponseHeader(name) {
            state(this);
            if(!arguments.length)throw new Bad("Missing header name");
            const k=string(name),s=state(this);
            if(!s.received)return null;
            try { return headers.lookup(s.received,k); } catch { return null; }
        }
        getAllResponseHeaders() {
            const h=state(this).received;
            return h?headers.encode(h,true):"";
        }
        send(body=null) {
            const s=state(this);
            if(s.ready!==1 || s.sent) invalid();
            const method=s.method;
            if(methodId(method)<=1) body=null;
            s.done=(status,url,bytes,fields)=>complete(s,status,url,bytes,fields);
            try {
                s.id=request(1,s.url,{__proto__:null,method,body,headers:s.fields},s);
            } catch {
                events.post(()=>{
                    if(state(this)===s && s.sent) finish(s,"error");
                });
            }
            s.sent=true;
            events.emit(this,"loadstart");
        }
        abort() {
            const s=state(this);
            if(s.sent) {
                stop(s);
                const empty=init(this,4,null,null,s.type);
                finish(empty,"abort");
                if(state(this)===empty) empty.ready=0;
            } else if(s.ready===4) init(this,0,null,null,s.type);
        }
    }
    const proto=XMLHttpRequest.prototype;
    Object.setPrototypeOf(XMLHttpRequest,events.EventTarget);
    Object.setPrototypeOf(proto,events.EventTarget.prototype);
    for(const type of ["readystatechange","loadstart","load","error","abort","loadend"])
        events.handlerProperty(proto,XMLHttpRequest,type);
    for(const object of [proto,XMLHttpRequest]) {
        let i=0;
        for(const name of ["UNSENT","OPENED","HEADERS_RECEIVED","LOADING","DONE"])
            events.constant(object,name,i++);
    }
    expose("XMLHttpRequest",XMLHttpRequest);
})
