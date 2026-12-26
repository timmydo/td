// Private wire codec for both realms. JSON sees only primitives
// and dense, null-prototype arrays. The graph itself can be cyclic.
(native=>{
    "use strict";
    const define=Object.defineProperty, read=Object.getOwnPropertyDescriptor;
    const keys=Object.keys, setProto=Object.setPrototypeOf, proto=Object.getPrototypeOf;
    const plain=Object.prototype, apply=Reflect.apply, text=String, big=BigInt;
    const Table=Map, get=Table.prototype.get, put=Table.prototype.set;
    const stringify=JSON.stringify, parse=JSON.parse, Failure=Error;
    function refuse(name="DataCloneError") {
        if(typeof name==="function")throw name();
        const e=new Failure(name==="DataCloneError"?"Unsupported data":"Too much data");
        define(e,"name",{__proto__:null,value:name,configurable:true});
        throw e;
    }
    function field(object,k,value) {
        define(object,k,{__proto__:null,value,enumerable:true,configurable:true,writable:true});
    }
    const Bytes=Uint8Array, View=DataView, move=ArrayBuffer.prototype.transfer;
    const typed=proto(Bytes.prototype), dv=View.prototype;
    const tag=read(typed,Symbol.toStringTag).get;
    const backing=read(typed,"buffer").get, offset=read(typed,"byteOffset").get;
    const length=read(typed,"length").get, copy=typed.set;
    const data=read(dv,"buffer").get, start=read(dv,"byteOffset").get;
    const size=read(dv,"byteLength").get;
    const constructors={__proto__:null,Int8Array,Uint8Array,Uint8ClampedArray,Int16Array,
        Uint16Array,Int32Array,Uint32Array,Float16Array,Float32Array,Float64Array,
        BigInt64Array,BigUint64Array,DataView};
    const character=String.fromCharCode, code=String.prototype.charCodeAt, join=Array.prototype.join;
    const iterator=Symbol.iterator, Bad=TypeError;
    function check(x) {
        if(native("dataKind",x)!=="buffer") refuse();
    }
    function transfers(list) {
        const buffers=setProto([],null), selected=new Table();
        if(list!==undefined) for(const x of list) {
            if(buffers.length>=4096 || apply(get,selected,[x])) refuse();
            check(x);
            apply(put,selected,[x,true]);
            buffers[buffers.length]=x;
        }
        function validate() {
            for(let i=0;i<buffers.length;i++) check(buffers[i]);
        }
        return {__proto__:null,selected,validate,
            finish(seen) {
                if(seen) {
                    validate();
                    for(let i=0;i<buffers.length;i++) {
                        const x=buffers[i], out=apply(get,seen,[x]);
                        if(out!==undefined) apply(copy,new Bytes(out),[new Bytes(x)]);
                    }
                }
                for(let i=0;i<buffers.length;i++) apply(move,buffers[i],[0]);
            }};
    }
    function post(value,options,allow,send) {
        if(options!=null && typeof options!=="object" && typeof options!=="function")
            throw new Bad("Expected transfer list or options");
        const method=options==null?undefined:options[iterator];
        const moves=transfers(options==null?undefined:method==null?options.transfer:
            {__proto__:null,[iterator](){return apply(method,options,[])}});
        const wire=encode(value,moves,allow);
        moves.validate();
        if(send(wire)) moves.finish();
    }
    function unpack(s) {
        const bytes=new Bytes(s.length);
        for(let i=0;i<s.length;i++) bytes[i]=apply(code,s,[i]);
        return apply(backing,bytes,[]);
    }
    // `most` bounds the text, `count` the values visited, of one graph;
    // `large` makes the error past either.
    function encode(value,moves,allow,most=262144,count=4096,large=undefined) {
        const pending=setProto([],null);
        function pack(x,node) {
            check(x);
            const bytes=new Bytes(x), n=apply(length,bytes,[]);
            units+=n;
            if(units>most) refuse(large);
            const chunks=setProto([],null), block=setProto([],null);
            for(let i=0;i<n;i++) {
                block[block.length]=bytes[i];
                if(block.length===128) {
                    chunks[chunks.length]=apply(character,null,block);
                    block.length=0;
                }
            }
            if(block.length) chunks[chunks.length]=apply(character,null,block);
            node[1]=apply(join,chunks,[""]);
        }
        const seen=new Table(), nodes=setProto([],null), stack=setProto([],null);
        let visits=0, units=0;
        function string(s) {
            units+=s.length;
            if(units>most) refuse(large);
            return s;
        }
        function take(x) {
            if(++visits>count) refuse(large);
            if(x===null || typeof x==="boolean") return x;
            if(typeof x==="string") return string(x);
            if(typeof x==="number") {
                if(x!==x || x===1/0 || x===-1/0) return setProto([-1,text(x)],null);
                if(x===0 && 1/x<0) return setProto([-2],null);
                return x;
            }
            if(typeof x==="undefined") return setProto([-3],null);
            if(typeof x==="bigint") return setProto([-4,string(text(x))],null);
            if(typeof x!=="object") refuse();
            let index=apply(get,seen,[x]);
            if(index===undefined) {
                const kind=native("dataKind",x);
                if(moves && (kind==="buffer" || kind==="typed" || kind==="view")) {
                    index=nodes.length;
                    apply(put,seen,[x,index]);
                    const node=setProto([-2,null],null);
                    nodes[index]=node;
                    if(kind==="buffer") {
                        if(apply(get,moves.selected,[x])) pending[pending.length]=[x,node];
                        else pack(x,node);
                    } else {
                        const view=kind==="view", b=apply(view?data:backing,x,[]);
                        check(b);
                        const name=view?"DataView":apply(tag,x,[]);
                        if(!constructors[name]) refuse();
                        nodes[index]=setProto([-3,name,take(b)[0],apply(view?start:offset,x,[]),
                                               apply(view?size:length,x,[])],null);
                    }
                    return setProto([index],null);
                }
                if(kind!=="array" &&
                   (kind!=="record" || (allow && !allow(x)) || (proto(x)!==plain && proto(x)!==null))) refuse();
                index=nodes.length;
                apply(put,seen,[x,index]);
                const pairs=setProto([],null);
                nodes[index]=setProto([kind==="array"?x.length:-1,pairs],null);
                stack[stack.length]={__proto__:null,x,pairs,fields:keys(x),i:0};
            }
            return setProto([index],null);
        }
        const root=take(value);
        while(stack.length) {
            const f=stack[stack.length-1];
            if(f.i===f.fields.length) {stack.length--;continue;}
            const k=f.fields[f.i++];
            if(!read(f.x,k)) continue;
            f.pairs[f.pairs.length]=string(k);
            f.pairs[f.pairs.length]=take(f.x[k]);
        }
        for(let i=0;i<pending.length;i++) pack(pending[i][0],pending[i][1]);
        return stringify(setProto([root,nodes],null));
    }
    function decode(wire,binary=false) {
        const data=parse(wire), list=data[1], out=setProto([],null);
        function value(x) {
            if(x===null || typeof x!=="object") return x;
            if(x[0]===-1) return +x[1];
            if(x[0]===-2) return -0;
            if(x[0]===-3) return undefined;
            if(x[0]===-4) return big(x[1]);
            return out[x[0]];
        }
        for(let i=0;i<list.length;i++) {
            const length=list[i][0];
            if(binary && length===-2) out[i]=unpack(list[i][1]);
            else if(length<0) out[i]={};
            else {out[i]=[];out[i].length=length;}
        }
        if(binary) for(let i=0;i<list.length;i++) {
            const node=list[i];
            if(node[0]===-3)
                out[i]=new constructors[node[1]](out[node[2]],node[3],node[4]);
        }
        for(let i=0;i<list.length;i++) {
            if(list[i][0]<-1) continue;
            const pairs=list[i][1];
            for(let j=0;j<pairs.length;j+=2)
                field(out[i],pairs[j],value(pairs[j+1]));
        }
        return value(data[0]);
    }
    return {__proto__:null,encode,decode,post,transfers};
})
