// Header lists never leave this closure. The host checks the wire form again.
((string,expose)=>{
    "use strict";
    const create=Object.create, keys=Object.keys, apply=Reflect.apply, Bad=TypeError;
    const get=WeakMap.prototype.get, set=WeakMap.prototype.set, lists=new WeakMap();
    const lower=String.prototype.toLowerCase, cut=String.prototype.slice, locate=String.prototype.indexOf;
    const sort=Array.prototype.sort, values=Array.prototype.values;
    const iterator=Symbol.iterator, exec=RegExp.prototype.exec;
    const badName=/[^!#$%&'*+.^_`|~0-9a-zA-Z-]/, badValue=/[^\t\x20-\x7e\x80-\xff]/;
    const override=/(^|,)[ \t]*(connect|trace|track)[ \t]*(,|$)/i;
    const reserved=create(null);
    for(const key of ["accept-charset","accept-encoding","access-control-request-headers",
        "access-control-request-method","connection","content-length","cookie","cookie2","date",
        "dnt","expect","host","keep-alive","origin","referer","set-cookie","set-cookie2","te",
        "trailer","transfer-encoding","upgrade","user-agent","via"]) reserved[key]=true;
    function state(h) {
        const s=apply(get,lists,[h]);
        if(!s)throw new Bad("Illegal invocation");
        return s;
    }
    function name(value) {
        const k=string(value);
        if(!k || apply(exec,badName,[k]))throw new Bad("Invalid header name");
        return apply(lower,k,[]);
    }
    function valueOf(value) {
        const v=string(value);
        if(apply(exec,badValue,[v]))throw new Bad("Invalid header value");
        let i=0,j=v.length;
        while(i<j && (v[i]===" "||v[i]==="\t"))i++;
        while(j>i && (v[j-1]===" "||v[j-1]==="\t"))j--;
        return apply(cut,v,[i,j]);
    }
    function change(s,key,value,mode) {
        const k=name(key), v=mode==="delete"?"":valueOf(value);
        if(s.guard==="locked")throw new Bad("Immutable headers");
        if(k==="set-cookie" || k==="set-cookie2")return;
        if(s.guard==="request") {
            if(reserved[k] || apply(cut,k,[0,4])==="sec-" || apply(cut,k,[0,6])==="proxy-")return;
            if((k==="x-http-method" || k==="x-http-method-override" || k==="x-method-override")
               && apply(exec,override,[v]))return;
        }
        const fields=s.fields;
        if(mode==="delete")delete fields[k];
        else fields[k]=mode==="append" && fields[k]!==undefined?fields[k]+", "+v:v;
    }
    function setup(h,guard,init) {
        const s={__proto__:null,guard,fields:create(null)};
        apply(set,lists,[h,s]);
        if(init===undefined)return h;
        if(init===null || (typeof init!=="object" && typeof init!=="function"))throw new Bad("Expected headers");
        const source=apply(get,lists,[init]);
        if(!source && init[iterator]!=null) {
            for(const pair of init) {
                if(pair===null || (typeof pair!=="object" && typeof pair!=="function"))throw new Bad("Expected pair");
                let key,value,count=0;
                for(const part of pair) {
                    if(count===0)key=part;
                    else if(count===1)value=part;
                    else throw new Bad("Expected pair");
                    count++;
                }
                if(count!==2)throw new Bad("Expected pair");
                change(s,key,value,"append");
            }
        } else {
            const fields=source?source.fields:init, names=keys(fields);
            for(let i=0;i<names.length;i++)change(s,names[i],fields[names[i]],"append");
        }
        return h;
    }
    function make(guard,init,type="") {
        const h=setup(create(Headers.prototype),guard,init),s=state(h);
        if(type && s.fields["content-type"]===undefined)change(s,"content-type",type,"set");
        return h;
    }
    function sorted(s) {return apply(sort,keys(s.fields),[]);}
    function entries(h,kind) {
        const s=state(h), names=sorted(s);
        for(let i=0;i<names.length;i++) {
            const k=names[i],v=s.fields[k];
            names[i]=kind===1?k:kind===2?v:[k,v];
        }
        return apply(values,names,[]);
    }
    function lookup(h,k) {
        return state(h).fields[name(k)]??null;
    }
    class Headers {
        constructor(init=undefined){setup(this,"none",init);}
        append(k,v){if(arguments.length<2)throw new Bad("Missing value");change(state(this),k,v,"append");}
        set(k,v){if(arguments.length<2)throw new Bad("Missing value");change(state(this),k,v,"set");}
        delete(k){if(!arguments.length)throw new Bad("Missing name");change(state(this),k,"","delete");}
        get(k){if(!arguments.length)throw new Bad("Missing name");return lookup(this,k);}
        has(k){if(!arguments.length)throw new Bad("Missing name");return lookup(this,k)!==null;}
        getSetCookie(){state(this);return [];}
        entries(){return entries(this,0);}
        keys(){return entries(this,1);}
        values(){return entries(this,2);}
        [iterator](){return entries(this,0);}
        forEach(callback,receiver=undefined) {
            const s=state(this), names=sorted(s);
            if(typeof callback!=="function")throw new Bad("Expected callback");
            for(let i=0;i<names.length;i++){
                const k=names[i];
                if(s.fields[k]!==undefined)apply(callback,receiver,[s.fields[k],k,this]);
            }
        }
    }
    function encode(h,pretty=false) {
        const s=state(h), names=sorted(s);
        if(!pretty && names.length>64)throw new Bad("Too many request headers");
        let text="";
        for(let i=0;i<names.length;i++){
            const k=names[i];
            if(!pretty && k.length+s.fields[k].length>8192-10)throw new Bad("Request header too long");
            text+=k+(pretty?": ":":")+s.fields[k]+(pretty?"\r\n":"\n");
        }
        return text;
    }
    function receive(text) {
        const h=make("response"),s=state(h);
        let i=0;
        while(i<text.length) {
            const end=apply(locate,text,["\n",i]),sep=apply(locate,text,[":",i]);
            if(sep<=i || end<=sep)throw new Bad("Malformed headers");
            change(s,apply(cut,text,[i,sep]),apply(cut,text,[sep+1,end]),"append");
            i=end+1;
        }
        s.guard="locked";
        return h;
    }
    function copy(h) {
        const guard=state(h).guard;
        const clone=make(guard==="locked"?"response":guard,h);
        state(clone).guard=guard;
        return clone;
    }
    expose("Headers",Headers);
    return {__proto__:null,make,encode,receive,copy,lookup,
        append:(h,k,v)=>change(state(h),k,v,"append")};
})
