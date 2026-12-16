// Installed only by the host's grant path.
((native) => {
    "use strict";
    const areas=new WeakMap(), weakGet=WeakMap.prototype.get;
    const apply=Reflect.apply, read=Reflect.get, write=Reflect.set, has=Reflect.has;
    const ownKeys=Reflect.ownKeys, descriptor=Reflect.getOwnPropertyDescriptor;
    const define=Reflect.defineProperty, drop=Reflect.deleteProperty;
    const setProto=Object.setPrototypeOf, stringify=String, Bad=TypeError, Failure=Error;

    function area(object, count, required) {
        const id=apply(weakGet,areas,[object]);
        if (id===undefined) throw new Bad("Illegal invocation");
        if (count<required) throw new Bad("Missing storage argument");
        return id;
    }
    function string(value) {
        if (typeof value==="symbol") throw new Bad("Expected a string");
        return stringify(value);
    }
    function store(id,key,value) {
        if (!native("storage",id,"set",key,string(value))) {
            const e=new Failure("Storage quota exceeded");
            define(e,"name",{__proto__:null,value:"QuotaExceededError",configurable:true});
            throw e;
        }
    }
    class Storage {
        constructor() { throw new Bad("Illegal constructor"); }
        get length() { return native("storage",area(this,0,0),"length"); }
        key(index) { return native("storage",area(this,arguments.length,1),"key",index>>>0); }
        getItem(key) {
            return native("storage",area(this,arguments.length,1),"get",string(key));
        }
        setItem(key,value) {
            store(area(this,arguments.length,2),string(key),value);
        }
        removeItem(key) {
            native("storage",area(this,arguments.length,1),"remove",string(key));
        }
        clear() { native("storage",area(this,0,0),"clear"); }
    }
    define(Storage.prototype,Symbol.toStringTag,{value:"Storage",configurable:true});
    define(globalThis,"Storage",{value:Storage,writable:true,configurable:true});

    function expose(name,id) {
        // Prototype members mask named getters. Methods still see every key.
        function visible(t,k) { return typeof k==="string" && !has(t,k); }
        function get(k) { return native("storage",id,"get",k); }
        const object=new Proxy(Object.create(Storage.prototype),{
            __proto__:null,
            get(t,k,r) {
                if (!visible(t,k)) return read(t,k,r);
                const value=get(k);
                return value===null ? undefined : value;
            },
            has(t,k) { return has(t,k) || (typeof k==="string" && get(k)!==null); },
            set(t,k,v,r) {
                if (r!==object || typeof k!=="string") return write(t,k,v,r);
                store(id,k,v);
                return true;
            },
            deleteProperty(t,k) {
                if (typeof k!=="string") return drop(t,k);
                native("storage",id,"remove",k);
                return true;
            },
            defineProperty(t,k,d) {
                if (typeof k!=="string") return define(t,k,d);
                const value=descriptor(d,"value"), configurable=descriptor(d,"configurable");
                if (!value || (configurable && !configurable.value)) return false;
                store(id,k,value.value);
                return true;
            },
            getOwnPropertyDescriptor(t,k) {
                if (!visible(t,k)) return descriptor(t,k);
                const value=get(k);
                if (value!==null)
                    return {__proto__:null,value,writable:true,enumerable:true,configurable:true};
            },
            ownKeys(t) {
                const keys=setProto([],null), n=native("storage",id,"length");
                for(let i=0;i<n;i++) {
                    const k=native("storage",id,"key",i);
                    if (visible(t,k)) keys[keys.length]=k;
                }
                const symbols=ownKeys(t);
                for(let i=0;i<symbols.length;i++) keys[keys.length]=symbols[i];
                return keys;
            },
            preventExtensions() { return false; },
            setPrototypeOf() { return false; }
        });
        areas.set(object,id);
        define(globalThis,name,{get(){return object},enumerable:true,configurable:true});
    }
    expose("localStorage",0);
    expose("sessionStorage",1);
})
