// A page owns JavaScript objects and a bounded outbox. Only a host
// with the corresponding live ticket can advance a connection.
((native,events,blobs,string,expose)=>{
    "use strict";
    const map=new WeakMap(), get=WeakMap.prototype.get, set=WeakMap.prototype.set;
    const slots=Object.create(null), define=Object.defineProperty, apply=Reflect.apply;
    const slice=String.prototype.slice, lower=String.prototype.toLowerCase;
    const index=String.prototype.indexOf, floor=Math.floor;
    function status(value) {
        const n=+value, lo=floor(n), fraction=n-lo;
        const code=fraction>0.5 || (fraction===0.5 && lo%2!==0)?lo+1:lo;
        return code===1000 || (code>=3000 && code<=4999)?code:null;
    }
    const Bad=TypeError, Invalid=SyntaxError, Full=RangeError, Failure=Error;
    function state(object) {
        const s=apply(get,map,[object]);
        if(!s) throw new Bad("Illegal invocation");
        return s;
    }
    function invalid() {
        const e=new Failure("Connection not open");
        define(e,"name",{__proto__:null,value:"InvalidStateError",configurable:true});
        throw e;
    }
    class WebSocket {
        constructor(url,protocols=undefined) {
            if(!arguments.length || protocols!==undefined) throw new Bad("Expected socket URL only");
            let ref=string(url);
            if(ref.length>2048) throw new Invalid("Invalid URL");
            let start=0,end=ref.length;
            while(start<end && ref[start]<=" ")start++;
            while(end>start && ref[end-1]<=" ")end--;
            ref=apply(slice,ref,[start,end]);
            if(apply(lower,apply(slice,ref,[0,4]),[])==="wss:")
                ref="https:"+apply(slice,ref,[4]);
            const address=ref.length>2048?null:native("url","join",ref,native("baseURI"));
            const id=address===null?null:native("socket",0,address);
            if(id===null) throw new Invalid("Expected a secure same-origin URL");
            const endpoint="wss:"+apply(slice,address,[6]);
            const origin=apply(slice,endpoint,[0,apply(index,endpoint,["/",6])]);
            const s={__proto__:null,id,endpoint,origin,target:this,ready:0,type:"blob"};
            slots[id]=s;
            apply(set,map,[this,s]);
            events.register(this,null,WebSocket);
        }
        get url(){return state(this).endpoint;}
        get protocol(){state(this);return "";}
        get extensions(){state(this);return "";}
        get readyState(){return state(this).ready;}
        get bufferedAmount(){
            const s=state(this);
            return s.ready===3?0:native("socket",1,s.id);
        }
        get binaryType(){return state(this).type;}
        set binaryType(value) {
            const s=state(this), type=string(value);
            if(type==="blob" || type==="arraybuffer") s.type=type;
        }
        send(value) {
            const s=state(this);
            if(!arguments.length) throw new Bad("Expected message");
            if(s.ready!==1) invalid();
            if(typeof value==="string"){
                if(value.length>1048576) throw new Full("Message too large");
                native("socket",3,s.id,value);
            } else {
                const blob=blobs.lookup(value);
                native("socket",4,s.id,blob?blob.bytes:value);
            }
        }
        close(code=undefined,reason="") {
            const s=state(this);
            const n=code===undefined?0:status(code), text=string(reason);
            if(n===null) throw new Invalid("Invalid code");
            if(text.length>123 || !native("socket",5,text)) throw new Invalid("Invalid reason");
            if(s.ready>=2) return;
            native("socket",2,s.id,n,n?text:"");
            s.ready=2;
        }
    }
    const proto=WebSocket.prototype;
    Object.setPrototypeOf(proto,events.EventTarget.prototype);
    Object.setPrototypeOf(WebSocket,events.EventTarget);
    for(const type of ["open","message","error","close"]) events.handlerProperty(proto,WebSocket,type);
    for(const object of [proto,WebSocket]){
        let i=0;
        for(const name of ["CONNECTING","OPEN","CLOSING","CLOSED"])
            events.constant(object,name,i++);
    }
    expose("WebSocket",WebSocket);
    return (id,kind,payload,code)=>{
        const s=slots[id];
        if(kind===0){
            s.ready=1;
            events.emit(s.target,"open");
        } else if(kind<=2){
            const e=new events.Event("message");
            const data=kind===1 || s.type==="arraybuffer"?payload:blobs.readBytes(payload,"blob");
            events.constant(e,"data",data);
            events.constant(e,"origin",s.origin);
            events.dispatch(s.target,e,true);
        } else {
            delete slots[id];
            s.ready=3;
            if(kind===4) events.emit(s.target,"error");
            const e=new events.Event("close");
            events.constant(e,"wasClean",kind===3);
            events.constant(e,"code",code);
            events.constant(e,"reason",payload);
            events.dispatch(s.target,e,true);
        }
    };
})
