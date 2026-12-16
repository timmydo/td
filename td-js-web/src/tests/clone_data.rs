use super::*;

#[test]
fn cloning_tracks_cycles_holes_and_shared_data_without_calling_setters() {
    let mut p = page("<body>", false);
    run(
        &mut p,
        r#"
        const a=[], obj={a,b:a}, m=new Map(), s=new Set([obj]);
        a.length=4; a[1]=m;
        m.set(obj,s);
        obj.when=new Date(1234);
        obj[Symbol()]=()=>{};
        Object.defineProperty(obj,"__proto__",{enumerable:true,value:a});
        let seen="";
        Object.defineProperty(obj,"read",{enumerable:true,get(){seen+="x";return this}});
        const result=structuredClone(obj);
        if(result===obj || result.a===a || result.b!==result.a ||
           result.__proto__!==result.a || result.read!==result || seen!=="x" ||
           Object.getPrototypeOf(result)!==Object.prototype || result.a.length!==4 ||
           0 in result.a || result.a[1]===m || !result.a[1].get(result).has(result) ||
           result.when===obj.when || result.when.getTime()!==1234) throw 1;
        const data=new ArrayBuffer(32), view=new Uint16Array(data,4,3);
        view[1]=234;
        const copy=structuredClone([view,new DataView(data,2,6),data,12n,undefined,NaN]);
        view[1]=0;
        if(copy[0].byteOffset!==4 || copy[0].length!==3 || copy[0][1]!==234 ||
           copy[0].buffer!==copy[2] || copy[1].buffer!==copy[2] || copy[2]===data ||
           copy[1].byteLength!==6 || copy[3]!==12n || copy[4]!==undefined || !isNaN(copy[5]))throw 2;
    "#,
    );
}

#[test]
fn transfers_commit_only_after_serializing_the_whole_graph() {
    let mut p = page("<body>", false);
    run(
        &mut p,
        r#"
        const a=new ArrayBuffer(8), b=new ArrayBuffer(8), v=new Uint8Array(a);
        const bad=transfer=>{try{structuredClone(1,{transfer});throw 1}catch(e){if(e.name!=="DataCloneError")throw e}};
    "#,
    );
    run(
        &mut p,
        r#"
        bad([a,b,a]);bad([a,v]);bad([a,new ArrayBuffer(1,{maxByteLength:2})]);
    "#,
    );
    run(
        &mut p,
        r#"
        try{structuredClone([a,()=>1],{transfer:[a,b]});throw 2}catch(e){if(e.name!=="DataCloneError")throw e}
        if(a.detached || b.detached)throw 3;
    "#,
    );
    run(
        &mut p,
        r#"
        const unused=new ArrayBuffer(1);
        const result=structuredClone({v,a,get late(){v[1]=231;return v}},{transfer:[a,unused]});
    "#,
    );
    run(
        &mut p,
        r#"
        if(!a.detached || !unused.detached || v.length || result.a!==result.v.buffer ||
           result.v!==result.late || result.v[1]!==231)throw 4;
    "#,
    );
    run(
        &mut p,
        r#"
        bad([b,a]);
    "#,
    );
    run(
        &mut p,
        r#"
        const c=new ArrayBuffer(2);
        try{structuredClone({get late(){c.transfer()}},{transfer:[b,c]});throw 5}catch(e){if(e.name!=="DataCloneError")throw e}
        if(b.detached)throw 6;
    "#,
    );
}

#[test]
fn clone_rejects_non_data_and_uses_captured_methods() {
    let mut p = page("<body>", false);
    run(
        &mut p,
        r#"
        const reject=x=>{try{structuredClone(x);throw 0}catch(e){if(e.name!=="DataCloneError")throw e}};
        let invoked=false;
        for(const x of [document,document.body,window,Symbol(),()=>{},Promise.resolve(1),
                       new Proxy({},{ownKeys(){invoked=true;return []}}),new WeakMap()])reject([x]);
        const a=new ArrayBuffer(4);
        try{structuredClone(1,{transfer:[a,a]});throw 1}catch(e){if(e.name!=="DataCloneError")throw e}
        if(invoked || a.byteLength!==4) throw 2;
        const err={};
        try{structuredClone({get a(){throw err}});throw 1}catch(e){if(e!==err)throw e}
        Object.keys=Reflect.apply=Object.defineProperty=Map.prototype.set=()=>{throw 3};
        Object.prototype.get=()=>{throw 4};
        const result=structuredClone({foo:[1,2]});
        if(result.foo[1]!==2)throw 5;
    "#,
    );
}

#[test]
fn clone_checks_each_view_and_record_even_after_a_getter_runs() {
    let mut p = page("<body>", false);
    run(
        &mut p,
        r#"
        const reject=x=>{try{structuredClone(x);throw 0}catch(e){if(e.name!=="DataCloneError")throw e}};
        for(const kind of [DataView,Uint16Array]){
            const b=new ArrayBuffer(16), v=new kind(b,4,3);
            reject({b,get detach(){b.transfer();return 0},v});
            reject(b);
            reject(v);
        }
        const growing=new ArrayBuffer(3,{maxByteLength:5});
        reject(growing);
        reject(new Uint8Array(growing));
        reject(new ArrayBuffer(3).transferToImmutable());
        class C {}
        reject(new C());
        for(const x of [document.body,new Event("x"),performance])
            reject(Object.setPrototypeOf(x,null));
        for(const options of [1,true,Symbol(),""])
            try{structuredClone(0,options);throw 1}catch(e){if(!(e instanceof TypeError))throw e}
        try{structuredClone();throw 1}catch(e){if(!(e instanceof TypeError))throw e}
        const r={__proto__:null,get first(){delete this.last;return 1},last:2};
        Object.defineProperty(Object.prototype,"first",{set(){throw 3}});
        const c=structuredClone(r);
        if(c.first!==1 || "last" in c || Object.getPrototypeOf(c)!==Object.prototype)throw 4;
        const key={get k(){m.clear();s.clear();return 2}};
        const m=new Map([[key,1],[2,2]]), s=new Set([key,3]);
        if(structuredClone(m).size!==2)throw 5;
        s.add(key);s.add(3);
        if(structuredClone(s).size!==2)throw 6;
        "#,
    );
}
