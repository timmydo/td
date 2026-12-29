// Only script-owned bytes and public controls enter this list.
((native,blobs,collect,expose,events)=>{
    "use strict";
    const get=WeakMap.prototype.get, put=WeakMap.prototype.set, apply=Reflect.apply;
    const create=Object.create, setProto=Object.setPrototypeOf, define=Object.defineProperty;
    const lists=new WeakMap(), busy=new WeakMap(), Bad=TypeError, Failure=DOMException;
    const string=String, well=String.prototype.toWellFormed, iterator=Symbol.iterator;
    const Buffer=ArrayBuffer, Bytes=Uint8Array, write=Bytes.prototype.set;
    function list(){return setProto([],null);}
    function text(v){
        if(typeof v==="symbol")throw new Bad("Expected a string");
        return apply(well,string(v),[]);
    }
    function state(object){
        const a=apply(get,lists,[object]);
        if(!a)throw new Bad("Illegal invocation");
        return a;
    }
    function name(k,n){
        if(!n)throw new Bad("Missing name");
        return text(k);
    }
    function entry(key,value,filename,n){
        if(n<2)throw new Bad("Missing value");
        const k=text(key), b=blobs.lookup(value);
        if(!b){
            if(n>2)throw new Bad("Expected a Blob");
            return [k,text(value)];
        }
        return [k,blobs.asFile(value,filename===undefined?undefined:text(filename))];
    }
    function replace(a,k,pair){
        let j=0;
        for(let i=0;i<a.length;i++){
            const p=a[i];
            if(p[0]!==k)a[j++]=p;
            else if(pair){a[j++]=pair;pair=null;}
        }
        if(pair)a[j++]=pair;
        a.length=j;
    }
    function entries(a,kind){
        let i=0;
        return {next(){
            if(i>=a.length){i=Infinity;return {done:true,value:undefined};}
            const p=a[i++];
            return {done:false,value:kind===0?p[0]:kind===1?p[1]:[p[0],p[1]]};
        },[iterator](){return this;}};
    }
    // A page can redirect super() on a derived constructor. Both
    // paths need a fresh Event with private event state.
    const protoOf=Object.getPrototypeOf, plain=Object.prototype;
    function dataEvent(type,init,proto){
        const event=new events.Event(type,init), d=init?.formData;
        state(d);
        setProto(event,proto);
        events.constant(event,"formData",d);
        return event;
    }
    class FormDataEvent {
        constructor(type,init){
            const proto=protoOf(this);
            return dataEvent(type,init,proto===plain?FormDataEvent.prototype:proto);
        }
    }
    setProto(FormDataEvent,events.Event);
    setProto(FormDataEvent.prototype,events.Event.prototype);
    class FormData {
        constructor(form=undefined,submitter=null){
            const a=list();
            apply(put,lists,[this,a]);
            if(form===undefined)return;
            if(apply(get,busy,[form]))throw new Failure("Already constructing form data","InvalidStateError");
            apply(put,busy,[form,true]);
            try{
                collect(form,submitter,(key,value)=>{
                    a[a.length]=[text(key),value===undefined?blobs.emptyFile():text(value)];
                });
                const data=create(FormData.prototype);
                apply(put,lists,[data,a]);
                const options={__proto__:null,bubbles:true,formData:data};
                events.dispatch(form,dataEvent("formdata",options,FormDataEvent.prototype),true);
                const copy=list();
                for(let i=0;i<a.length;i++)copy[i]=a[i];
                apply(put,lists,[this,copy]);
            }finally{apply(put,busy,[form,false]);}
        }
        append(k,v,filename=undefined){
            const a=state(this),p=entry(k,v,filename,arguments.length);
            a[a.length]=p;
        }
        set(k,v,filename=undefined){
            const a=state(this),p=entry(k,v,filename,arguments.length);
            replace(a,p[0],p);
        }
        delete(k){replace(state(this),name(k,arguments.length),null);}
        get(k){
            const a=state(this),key=name(k,arguments.length);
            for(let i=0;i<a.length;i++)if(a[i][0]===key)return a[i][1];
            return null;
        }
        has(k){
            const a=state(this),key=name(k,arguments.length);
            for(let i=0;i<a.length;i++)if(a[i][0]===key)return true;
            return false;
        }
        getAll(k){
            const a=state(this),key=name(k,arguments.length),result=list();
            for(let i=0;i<a.length;i++)if(a[i][0]===key)result[result.length]=a[i][1];
            return setProto(result,ArrayPrototype);
        }
        keys(){return entries(state(this),0);}
        values(){return entries(state(this),1);}
        entries(){return entries(state(this),2);}
        [iterator](){return entries(state(this),2);}
        forEach(callback,receiver=undefined){
            const a=state(this);
            if(typeof callback!=="function")throw new Bad("Expected a callback");
            for(let i=0;i<a.length;i++)apply(callback,receiver,[a[i][1],a[i][0],this]);
        }
    }
    const ArrayPrototype=Array.prototype;
    for(const type of [FormData,FormDataEvent]){
        define(type.prototype,Symbol.toStringTag,{value:type.name,configurable:true});
        expose(type.name,type);
    }
    function multipart(a,limit,boundary){
        const parts=list();
        let size=0;
        function add(bytes){
            size+=native("blob","size",bytes);
            if(size>limit)throw new Bad("Form too large");
            parts[parts.length]=bytes;
        }
        function part(s,mode=0){
            if(s.length>limit-size)throw new Bad("Form too large");
            add(native("blob","encode",s,mode,limit-size));
        }
        const prefix="--"+boundary;
        for(let i=0;i<a.length;i++){
            const key=a[i][0], value=a[i][1];
            part(prefix+'\r\nContent-Disposition: form-data; name="');
            part(key,3);
            if(typeof value==="string"){
                part('"\r\n\r\n');
                part(value,2);
            }else{
                const b=blobs.lookup(value);
                part('"; filename="');
                part(b.name,4);
                part('"\r\nContent-Type: '+(b.type||"application/octet-stream")+'\r\n\r\n');
                add(b.bytes);
            }
            part('\r\n');
        }
        part(prefix+'--\r\n');
        const bytes=new Buffer(size), out=new Bytes(bytes);
        let offset=0;
        for(let i=0;i<parts.length;i++){
            const piece=parts[i];
            apply(write,out,[new Bytes(piece),offset]);
            offset+=native("blob","size",piece);
        }
        if(!native("blob","separated",bytes,a.length+1))return null;
        return {__proto__:null,bytes,size,type:"multipart/form-data; boundary="+boundary};
    }
    return (body,limit)=>{
        const a=apply(get,lists,[body]);
        if(!a)return null;
        try {
            for(let i=0;i<8;i++){
                const value=multipart(a,limit,native("blob","boundary"));
                if(value)return value;
            }
        } catch { throw new Bad("Invalid form body"); }
        throw new Bad("No multipart boundary");
    };
})
