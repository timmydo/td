// The native calls take and return strings only. Both wrappers reach
// the same private state, including when href replaces the pair list.
((native) => {
    "use strict";
    const apply=Reflect.apply, create=Object.create, setProto=Object.setPrototypeOf;
    const define=Object.defineProperty, ownKeys=Reflect.ownKeys, get=WeakMap.prototype.get;
    const descriptor=Reflect.getOwnPropertyDescriptor;
    const put=WeakMap.prototype.set, sort=Array.prototype.sort, iter=Symbol.iterator;
    const stringify=String, well=String.prototype.toWellFormed, slice=String.prototype.slice;
    const index=String.prototype.indexOf, last=String.prototype.lastIndexOf;
    const Bad=TypeError, Limit=RangeError;
    const urls=new WeakMap(), params=new WeakMap(), cursors=new WeakMap();
    function required(n,min=1) {
        if(n<min) throw new Bad("Missing argument");
    }
    function state(table,object) {
        const s=apply(get,table,[object]);
        if(!s) throw new Bad("Illegal invocation");
        return s;
    }
    function rawString(value) {
        if(typeof value==="symbol") throw new Bad("Expected a string");
        return stringify(value);
    }
    // Check UTF-16 length before a rope can flatten. The host also
    // enforces its UTF-8 limits after conversion.
    const componentLimit=native("url","componentLimit");
    function string(value,limit=componentLimit) {
        const raw=rawString(value);
        if(raw.length>limit) throw new Limit("Form input too long");
        return apply(well,raw,[]);
    }
    function part(s,i,j) { return apply(slice,s,[i,j]); }
    function find(s,c,i=0) { return apply(index,s,[c,i]); }
    function pairs() { return setProto([],null); }
    function add(list,k,v) { list[list.length]=[k,v]; }
    function parsePairs(text) {
        const list=pairs();
        for(let start=0;start<text.length;) {
            let end=find(text,"&",start);
            if(end<0) end=text.length;
            if(end!==start) {
                const field=part(text,start,end), eq=find(field,"=");
                add(list,native("url","decode",eq<0?field:part(field,0,eq)),
                    eq<0?"":native("url","decode",part(field,eq+1)));
            }
            start=end+1;
        }
        return list;
    }
    function serialize(list,limit) {
        let text="";
        for(let i=0;i<list.length;i++) {
            const pair=list[i];
            const field=(i?"&":"")+native("url","encode",pair[0])+"="+native("url","encode",pair[1]);
            if(limit!==undefined && text.length+field.length>limit) throw new Bad("Invalid body");
            text+=field;
        }
        return text;
    }
    function object(v) {
        return v!==null && (typeof v==="object" || typeof v==="function");
    }
    function from(init) {
        if(!object(init)) {
            const text=string(init,1048576);
            return parsePairs(part(text,0,1)==="?"?part(text,1):text);
        }
        const list=pairs(), method=init[iter];
        if(method===undefined || method===null) {
            const names=ownKeys(init), seen=create(null);
            for(let i=0;i<names.length;i++) {
                const key=names[i], desc=descriptor(init,key);
                if(!desc || !desc.enumerable) continue;
                const k=string(key), v=string(init[key]);
                if(seen[k]===undefined) {
                    seen[k]=list.length;
                    add(list,k,v);
                } else list[seen[k]][1]=v;
            }
        } else {
            // Look up @@iterator once. Abrupt pair conversion closes the iterator.
            for(const entry of {[iter](){return apply(method,init,[])}}) {
                if(!object(entry)) throw new Bad("Expected a pair");
                const pair=pairs();
                for(const value of entry) {
                    if(pair.length===2) throw new Bad("Expected a pair");
                    pair[pair.length]=string(value);
                }
                if(pair.length!==2) throw new Bad("Expected a pair");
                list[list.length]=pair;
            }
        }
        return list;
    }
    function update(s,list) {
        if(s.url) {
            const u=s.url, text=serialize(list);
            const href=native("url","parse",u.origin+u.path+(text?"?"+text:"")+u.hash);
            if(href===null) throw new Limit("URL too long");
            s.url=parts(href);
        }
        s.list=list;
    }
    function edit(s,action,name,value) {
        const list=pairs();
        let inserted=false;
        for(let i=0;i<s.list.length;i++) {
            const pair=s.list[i];
            if(action==="set" && pair[0]===name) {
                if(!inserted) add(list,name,value);
                inserted=true;
            } else if(action!=="delete" || pair[0]!==name ||
                      (value!==undefined && pair[1]!==value)) {
                list[list.length]=pair;
            }
        }
        if(action==="append" || (action==="set" && !inserted)) add(list,name,value);
        if(action==="sort") apply(sort,list,[(a,b)=>a[0]<b[0]?-1:a[0]>b[0]?1:0]);
        update(s,list);
    }
    const iterator=create(Iterator.prototype);
    define(iterator,Symbol.toStringTag,{value:"URLSearchParams Iterator",configurable:true});
    define(iterator,"next",{writable:true,configurable:true,enumerable:true,value:{
        next() {
            const c=state(cursors,this), list=c.s.list;
            if(c.i>=list.length) return {value:undefined,done:true};
            const pair=list[c.i++];
            return {value:c.kind===2?[pair[0],pair[1]]:pair[c.kind],done:false};
        }
    }.next});
    function cursor(object,kind) {
        const it=create(iterator);
        apply(put,cursors,[it,{s:state(params,object),kind,i:0}]);
        return it;
    }
    class URLSearchParams {
        constructor(init="") {
            apply(put,params,[this,{url:null,list:from(init)}]);
        }
        get size(){return state(params,this).list.length;}
        append(name,value) {
            const s=state(params,this);
            required(arguments.length,2);
            const k=string(name), v=string(value);
            if(s.url) edit(s,"append",k,v);
            else add(s.list,k,v);
        }
        delete(name,value=undefined) {
            const s=state(params,this);
            required(arguments.length);
            edit(s,"delete",string(name),value===undefined?undefined:string(value));
        }
        get(name) {
            const s=state(params,this);
            required(arguments.length);
            const k=string(name), list=s.list;
            for(let i=0;i<list.length;i++) if(list[i][0]===k) return list[i][1];
            return null;
        }
        getAll(name) {
            const s=state(params,this);
            required(arguments.length);
            const k=string(name), list=s.list, result=[];
            for(let i=0;i<list.length;i++) if(list[i][0]===k) {
                define(result,result.length,{__proto__:null,value:list[i][1],
                    enumerable:true,writable:true,configurable:true});
            }
            return result;
        }
        has(name,value=undefined) {
            const s=state(params,this);
            required(arguments.length);
            const k=string(name), v=value===undefined?undefined:string(value), list=s.list;
            for(let i=0;i<list.length;i++) {
                if(list[i][0]===k && (v===undefined || list[i][1]===v)) return true;
            }
            return false;
        }
        set(name,value) {
            const s=state(params,this);
            required(arguments.length,2);
            edit(s,"set",string(name),string(value));
        }
        sort(){edit(state(params,this),"sort");}
        keys(){return cursor(this,0);}
        values(){return cursor(this,1);}
        entries(){return cursor(this,2);}
        forEach(callback,thisArg=undefined) {
            const s=state(params,this);
            if(typeof callback!=="function") throw new Bad("Expected a callback");
            for(let i=0;i<s.list.length;i++) {
                const pair=s.list[i];
                apply(callback,thisArg,[pair[1],pair[0],this]);
            }
        }
        toString(){return serialize(state(params,this).list);}
    }
    define(URLSearchParams.prototype,iter,
           {value:URLSearchParams.prototype.entries,configurable:true,writable:true});

    // Split only the canonical serialization from td-url.
    function parts(href) {
        const scheme=find(href,":"), start=find(href,"/",scheme+3);
        const protocol=part(href,0,scheme+1), host=part(href,scheme+3,start);
        const colon=apply(last,host,[":"]);
        const portAt=colon>apply(last,host,["]"])?colon:host.length;
        const hashAt=find(href,"#"), end=hashAt<0?href.length:hashAt;
        const queryAt=find(href,"?"), pathEnd=queryAt<0 || queryAt>end?end:queryAt;
        return {href,protocol,host,hostname:part(host,0,portAt),port:part(host,portAt+1),
                origin:part(href,0,start),path:part(href,start,pathEnd),
                query:part(href,pathEnd,end),hash:part(href,end)};
    }
    function replace(s,href) {
        const u=parts(href);
        if(!s.url || s.url.query!==u.query) s.list=parsePairs(part(u.query,1));
        s.url=u;
    }
    function init(object,href) {
        if(href===null) throw new Bad("Invalid URL");
        const wrapper=create(URLSearchParams.prototype), s={url:null,wrapper,list:null};
        replace(s,href);
        apply(put,params,[wrapper,s]);
        apply(put,urls,[object,s]);
        return object;
    }
    function parse(n,input,base) {
        required(n);
        const text=rawString(input), ref=base===undefined?undefined:rawString(base);
        if(text.length>maxAddress) return null;
        if(ref===undefined) return native("url","parse",text);
        if(ref.length>maxAddress) return null;
        const origin=native("url","parse",ref);
        return origin===null?null:native("url","join",text,origin);
    }
    function change(object,field,value) {
        const s=state(urls,object), text=rawString(value), u=s.url;
        if(text.length>maxAddress) return;
        let protocol=u.protocol, host=u.host, path=u.path, query=u.query, hash=u.hash;
        if(field==="protocol") {
            for(let i=0;i<text.length;i++) {
                const c=part(text,i,i+1);
                if(c==="\n" || c==="\t" || c==="\r") continue;
                if(c<=" ") return;
                break;
            }
            const at=find(text,":");
            protocol=(at<0?text:part(text,0,at))+":";
            if(find(protocol,"/")>=0 || find(protocol,"\\")>=0) return;
        } else if(field==="host" || field==="hostname" || field==="port") {
            if(find(text,"/")>=0 || find(text,"\\")>=0 || find(text,"?")>=0 ||
               find(text,"#")>=0 || find(text,"@")>=0) return;
            if(field==="port") host=u.hostname+(text?":"+text:"");
            else {
                const hasPort=apply(last,text,[":"])>apply(last,text,["]"]);
                if(field==="hostname" && hasPort) return;
                host=text+(!hasPort && u.port?":"+u.port:"");
            }
        } else {
            const prefix=field==="query"?"?":field==="hash"?"#":"";
            const raw=prefix && part(text,0,1)===prefix?part(text,1):text;
            const encoded=native("url",field,raw);
            if(encoded===null) return;
            if(field==="path") {
                const lead=part(encoded,0,1);
                path=(lead==="/" || lead==="\\"?"":"/")+encoded;
            }
            else if(field==="query") query=text?"?"+encoded:"";
            else hash=text?"#"+encoded:"";
        }
        const href=native("url","parse",protocol+"//"+host+path+query+hash);
        if(href!==null) replace(s,href);
    }
    class URL {
        constructor(input,base=undefined){init(this,parse(arguments.length,input,base));}
        static canParse(input,base=undefined){return parse(arguments.length,input,base)!==null;}
        static parse(input,base=undefined) {
            const href=parse(arguments.length,input,base);
            return href===null?null:init(create(URL.prototype),href);
        }
        get href(){return state(urls,this).url.href;}
        set href(value) {
            const s=state(urls,this), href=parse(1,value);
            if(href===null) throw new Bad("Invalid URL");
            replace(s,href);
        }
        get origin(){return state(urls,this).url.origin;}
        get protocol(){return state(urls,this).url.protocol;}
        set protocol(v){change(this,"protocol",v);}
        get username(){state(urls,this);return "";}
        set username(v){state(urls,this);rawString(v);}
        get password(){state(urls,this);return "";}
        set password(v){state(urls,this);rawString(v);}
        get host(){return state(urls,this).url.host;}
        set host(v){change(this,"host",v);}
        get hostname(){return state(urls,this).url.hostname;}
        set hostname(v){change(this,"hostname",v);}
        get port(){return state(urls,this).url.port;}
        set port(v){change(this,"port",v);}
        get pathname(){return state(urls,this).url.path;}
        set pathname(v){change(this,"path",v);}
        get search(){const q=state(urls,this).url.query;return q.length>1?q:"";}
        set search(v){change(this,"query",v);}
        get searchParams(){return state(urls,this).wrapper;}
        get hash(){const h=state(urls,this).url.hash;return h.length>1?h:"";}
        set hash(v){change(this,"hash",v);}
        toString(){return state(urls,this).url.href;}
        toJSON(){return state(urls,this).url.href;}
    }
    function expose(type) {
        const proto=type.prototype;
        for(const name of Object.getOwnPropertyNames(proto)) {
            if(name!=="constructor") define(proto,name,{enumerable:true});
        }
        define(proto,Symbol.toStringTag,{value:type.name,configurable:true});
        define(globalThis,type.name,{value:type,writable:true,configurable:true});
    }
    define(URL,"canParse",{enumerable:true});
    define(URL,"parse",{enumerable:true});
    expose(URL);
    expose(URLSearchParams);
    const address=native("documentURL");
    if(address!==null) {
        class Location {
            constructor(){throw new Bad("Illegal constructor");}
        }
        define(Location.prototype,Symbol.toStringTag,{value:"Location",configurable:true});
        const location=create(Location.prototype), history=native("hasHistory");
        function navigate(receiver,op,value) {
            if(receiver!==location) throw new Bad("Illegal invocation");
            const text=rawString(value);
            if(text.length>maxAddress || !native("history",op,apply(well,text,[])))
                throw new Bad("Invalid URL");
        }
        if(history) {
            const methods={
                assign(url){ required(arguments.length); navigate(this,"assign",url); },
                replace(url){ required(arguments.length); navigate(this,"locationReplace",url); },
                reload(){
                    if(this!==location) throw new Bad("Illegal invocation");
                    native("history","reload");
                }
            };
            for(const name of ["assign","replace","reload"])
                define(location,name,{enumerable:true,value:methods[name]});
        }
        for(const name of ["href","origin","protocol","host","hostname","port","pathname","search","hash"]) {
            const d={__proto__:null,enumerable:true,get(){
                if(this!==location) throw new Bad("Illegal invocation");
                const u=parts(native("documentURL"));
                if(name==="hash") return u.hash.length>1?u.hash:"";
                if(name==="search") return u.query.length>1?u.query:"";
                return name==="pathname"?u.path:u[name];
            }};
            if(history && name==="href") d.set={set(value) {
                navigate(this,"assign",value);
            }}.set;
            if(history && name==="hash") d.set={set(value) {
                if(this!==location) throw new Bad("Illegal invocation");
                const text=rawString(value);
                if(text.length<=maxAddress) native("history","fragment",part(text,0,1)==="#"?part(text,1):text);
            }}.set;
            define(location,name,d);
        }
        define(location,"toString",{enumerable:true,value:{
            toString() {
                if(this!==location) throw new Bad("Illegal invocation");
                return native("documentURL");
            }
        }.toString});
        define(globalThis,"Location",{value:Location,writable:true,configurable:true});
        const realm=globalThis;
        const exposed={__proto__:null,enumerable:true,get(){
            if(this!==realm) throw new Bad("Illegal invocation");
            return location;
        }};
        if(history) exposed.set={set(value){
            if(this!==realm) throw new Bad("Illegal invocation");
            location.href=value;
        }}.set;
        define(realm,"location",exposed);
    }
    return (body,limit)=>serialize(state(params,body).list,limit);
})
