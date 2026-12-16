// UTF-8 in page and dedicated worker realms. Hold only the trailing
// bytes of one unfinished scalar between calls to decode().
(native=>{
    "use strict";
    const apply=Reflect.apply, define=Object.defineProperty;
    const Bad=TypeError, Limit=RangeError, stringify=String;
    const Weak=WeakMap, get=Weak.prototype.get, set=Weak.prototype.set;
    const encoders=new Weak(), decoders=new Weak();
    const slice=String.prototype.slice, lower=String.prototype.toLowerCase;
    const Bytes=Uint8Array, write=Bytes.prototype.set, isView=ArrayBuffer.isView;
    const array=Object.getPrototypeOf(Bytes.prototype), view=DataView.prototype;
    const getter=(proto,name)=>Object.getOwnPropertyDescriptor(proto,name).get;
    const size=getter(ArrayBuffer.prototype,"byteLength");
    const resizable=getter(ArrayBuffer.prototype,"resizable");
    const immutable=getter(ArrayBuffer.prototype,"immutable");
    const detached=getter(ArrayBuffer.prototype,"detached");
    const tag=getter(array,Symbol.toStringTag);
    const info=proto=>[getter(proto,"buffer"),getter(proto,"byteOffset"),getter(proto,"byteLength")];
    const typed=info(array), data=info(view), limit=native("blob","limit");
    function state(table,obj) {
        const s=apply(get,table,[obj]);
        if(!s) throw new Bad("Illegal invocation");
        return s;
    }
    function string(value) {
        if(typeof value==="symbol") throw new Bad("Expected a string");
        const s=stringify(value);
        if(s.length>limit) throw new Limit("Text input too large");
        return s;
    }
    function options(o) {
        if(o!=null && typeof o!=="object" && typeof o!=="function") throw new Bad("Invalid options");
        return o;
    }
    // Read the internal range after conversions. No user properties,
    // subarray method or species constructor gets a private buffer.
    function range(input,destination) {
        const kind=apply(tag,input,[]);
        if(destination && kind!=="Uint8Array") throw new Bad("Expected Uint8Array");
        let bytes=input,offset=0,length;
        if(isView(input)) {
            const fields=kind===undefined?data:typed;
            bytes=apply(fields[0],input,[]);
            offset=apply(fields[1],input,[]);
            length=apply(fields[2],input,[]);
        } else length=apply(size,bytes,[]);
        if(apply(resizable,bytes,[])) throw new Bad("Expected a fixed buffer");
        if(destination && apply(detached,bytes,[])) return new Bytes(0);
        if(destination && apply(immutable,bytes,[])) throw new Bad("Expected a writable buffer");
        if(length>limit && !destination) throw new Limit("Text input too large");
        return new Bytes(bytes,offset,length);
    }
    function encode(text) {
        return new Bytes(native("blob","encode",text,0,limit));
    }
    class TextEncoder {
        constructor(){apply(set,encoders,[this,true]);}
        get encoding(){state(encoders,this);return "utf-8";}
        encode(input=""){state(encoders,this);return encode(string(input));}
        encodeInto(input,destination) {
            state(encoders,this);
            if(arguments.length<2) throw new Bad("Missing input or destination");
            const text=string(input), target=range(destination,true);
            const capacity=apply(typed[2],target,[]);
            const read=native("blob","prefix",text,capacity);
            const bytes=encode(apply(slice,text,[0,read]));
            apply(write,target,[bytes]);
            return {read,written:apply(typed[2],bytes,[])};
        }
    }
    function space(c){return c===" " || c==="\t" || c==="\n" || c==="\r" || c==="\f";}
    function utf8(text) {
        let i=0,end=text.length;
        while(i<end && space(text[i]))i++;
        while(end>i && space(text[end-1]))end--;
        if(end-i>18) return false;
        const name=apply(lower,apply(slice,text,[i,end]),[]);
        return name==="utf-8" || name==="utf8" || name==="unicode-1-1-utf-8" ||
               name==="unicode11utf8" || name==="unicode20utf8" || name==="x-unicode20utf8";
    }
    // Only a potentially valid suffix can be deferred. In particular
    // a bad second byte already determines an overlong or surrogate.
    function complete(bytes,n) {
        let i=n-1;
        while(i>=0 && n-i<=3 && (bytes[i]&192)===128)i--;
        if(i<0 || n-i>3) return n;
        const first=bytes[i];
        if(first<194 || first>244) return n;
        const width=first<224?2:first<240?3:4;
        if(n-i>=width) return n;
        if(n-i>1) {
            const second=bytes[i+1];
            if((first===224 && second<160) || (first===237 && second>159) ||
               (first===240 && second<144) || (first===244 && second>143)) return n;
        }
        return i;
    }
    class TextDecoder {
        constructor(label="utf-8",init=undefined) {
            const text=string(label), o=options(init);
            const fatal=!!o?.fatal, ignore=!!o?.ignoreBOM;
            if(!utf8(text)) throw new Limit("Unsupported encoding");
            apply(set,decoders,[this,{fatal,ignore,pending:null,started:false}]);
        }
        get encoding(){state(decoders,this);return "utf-8";}
        get fatal(){return state(decoders,this).fatal;}
        get ignoreBOM(){return state(decoders,this).ignore;}
        decode(input=undefined,init=undefined) {
            const s=state(decoders,this);
            let bytes=input===undefined?new Bytes(0):range(input,false);
            const stream=!!options(init)?.stream;
            // A stream getter may have transferred the input.
            if(input!==undefined) bytes=range(input,false);
            let n=apply(typed[2],bytes,[]);
            if(s.pending) {
                const before=apply(typed[2],s.pending,[]);
                n+=before;
                if(n>limit) throw new Limit("Text input too large");
                const joined=new Bytes(n);
                apply(write,joined,[s.pending]);
                apply(write,joined,[bytes,before]);
                bytes=joined;
            }
            const end=stream?complete(bytes,n):n;
            const buffer=apply(typed[0],bytes,[]), offset=apply(typed[1],bytes,[]);
            const started=s.started;
            s.started=false;
            s.pending=null;
            const text=native("blob","utf8",new Bytes(buffer,offset,end),+s.fatal,+(!s.ignore&&!started));
            if(stream) {
                s.started=started || end!==0;
                if(end<n) {
                    s.pending=new Bytes(n-end);
                    apply(write,s.pending,[new Bytes(buffer,offset+end,n-end)]);
                }
            }
            return text;
        }
    }
    for(const ctor of [TextEncoder,TextDecoder]){
        for(const name of Object.getOwnPropertyNames(ctor.prototype)){
            if(name!=="constructor") define(ctor.prototype,name,{enumerable:true});
        }
        define(ctor.prototype,Symbol.toStringTag,{value:ctor.name,configurable:true});
        define(globalThis,ctor.name,{value:ctor,writable:true,configurable:true});
    }
})
