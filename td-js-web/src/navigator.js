// Installed before author code in both page and dedicated worker realms.
((native,realm)=>{
    "use strict";
    const apply=Reflect.apply, define=Object.defineProperty;
    const Bad=TypeError, Failure=DOMException;
    function expose(ctor,name){
        define(globalThis,ctor.name,{__proto__:null,value:ctor,writable:true,configurable:true});
        define(ctor.prototype,Symbol.toStringTag,{__proto__:null,value:ctor.name,configurable:true});
        const value=Object.create(ctor.prototype);
        define(globalThis,name,{__proto__:null,value,enumerable:true,configurable:true});
        return value;
    }
    const Info=realm==="worker"
        ?class WorkerNavigator {constructor(){throw new Bad("Illegal constructor");}}
        :class Navigator {constructor(){throw new Bad("Illegal constructor");}};
    const info=expose(Info,"navigator");
    function property(key,value){
        define(Info.prototype,key,{__proto__:null,enumerable:true,configurable:true,get(){
            if(this!==info)throw new Bad("Illegal invocation");
            return value;
        }});
    }
    property("userAgent",native("userAgent"));
    property("language","en-US");
    property("languages",Object.freeze(["en-US"]));
    property("onLine",true);

    const Bytes=Uint8Array, typed=Object.getPrototypeOf(Bytes.prototype);
    const getter=name=>Object.getOwnPropertyDescriptor(typed,name).get;
    const tag=getter(Symbol.toStringTag), buffer=getter("buffer");
    const offset=getter("byteOffset"), size=getter("byteLength"), write=typed.set;
    const isView=ArrayBuffer.isView;
    const integers={__proto__:null,Int8Array,Uint8Array,Uint8ClampedArray,
        Int16Array,Uint16Array,Int32Array,Uint32Array,BigInt64Array,BigUint64Array};

    function random(count){
        const bytes=native("randomBytes",count);
        if(bytes===null)throw new Failure("Randomness unavailable","OperationError");
        return new Bytes(bytes);
    }
    class Crypto {
        constructor(){throw new Bad("Illegal constructor");}
        getRandomValues(array){
            if(this!==crypto || !isView(array))throw new Bad("Expected an ArrayBufferView");
            if(!integers[apply(tag,array,[])])
                throw new Failure("Expected an integer array","TypeMismatchError");
            const bytes=apply(buffer,array,[]);
            // The engine tests the backing buffer locally, even in a site child.
            if(native("dataKind",bytes)!=="buffer")throw new Bad("Expected a writable fixed buffer");
            const n=apply(size,array,[]);
            if(n>65536)throw new Failure("Too many bytes","QuotaExceededError");
            if(n){
                const target=new Bytes(bytes,apply(offset,array,[]),n);
                apply(write,target,[random(n)]);
            }
            return array;
        }
        randomUUID(){
            if(this!==crypto)throw new Bad("Illegal invocation");
            const bytes=random(16), hex="0123456789abcdef";
            bytes[6]=(bytes[6]&15)|64;
            bytes[8]=(bytes[8]&63)|128;
            let text="";
            for(let i=0;i<16;i++){
                if(i===4 || i===6 || i===8 || i===10)text+="-";
                text+=hex[bytes[i]>>4]+hex[bytes[i]&15];
            }
            return text;
        }
    }
    define(Crypto.prototype,"getRandomValues",{__proto__:null,enumerable:true});
    if(realm==="https" || realm==="worker")
        define(Crypto.prototype,"randomUUID",{__proto__:null,enumerable:true});
    else delete Crypto.prototype.randomUUID;
    const crypto=expose(Crypto,"crypto");
})
