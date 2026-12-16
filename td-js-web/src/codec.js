// Private wire codec for both realms. JSON sees only primitives
// and dense, null-prototype arrays. The graph itself can be cyclic.
(native=>{
    "use strict";
    const define=Object.defineProperty, read=Object.getOwnPropertyDescriptor;
    const keys=Object.keys, setProto=Object.setPrototypeOf, proto=Object.getPrototypeOf;
    const plain=Object.prototype, apply=Reflect.apply, text=String, big=BigInt;
    const Table=Map, get=Table.prototype.get, put=Table.prototype.set;
    const stringify=JSON.stringify, parse=JSON.parse, Failure=Error;
    function refuse() {
        const e=new Failure("Unsupported data");
        define(e,"name",{__proto__:null,value:"DataCloneError",configurable:true});
        throw e;
    }
    function field(object,k,value) {
        define(object,k,{__proto__:null,value,enumerable:true,configurable:true,writable:true});
    }
    function encode(value,transfer,allow) {
        if(transfer!==undefined) refuse();
        const seen=new Table(), nodes=setProto([],null), stack=setProto([],null);
        let visits=0, units=0;
        function string(s) {
            units+=s.length;
            if(units>262144) refuse();
            return s;
        }
        function take(x) {
            if(++visits>4096) refuse();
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
        return stringify(setProto([root,nodes],null));
    }
    function decode(wire) {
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
            if(length<0) out[i]={};
            else {out[i]=[];out[i].length=length;}
        }
        for(let i=0;i<list.length;i++) {
            const pairs=list[i][1];
            for(let j=0;j<pairs.length;j+=2)
                field(out[i],pairs[j],value(pairs[j+1]));
        }
        return value(data[0]);
    }
    return {__proto__:null,encode,decode};
})
