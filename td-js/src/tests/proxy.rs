use super::run::cases;

#[test]
fn reactive_state() {
    cases(&[(
        r#"
        const deps = new WeakMap(), rendered = [];
        let active;
        function effect(f) {
            active = f;
            try { f() } finally { active = null }
        }
        function watch(target) {
            return new Proxy(target, {
                get(t, key, receiver) {
                    if (active) {
                        const fields = deps.getOrInsertComputed(t, () => new Map());
                        fields.getOrInsertComputed(key, () => new Set()).add(active)
                    }
                    return Reflect.get(t, key, receiver)
                },
                set(t, key, value, receiver) {
                    const prev = Reflect.get(t, key, receiver);
                    const ok = Reflect.set(t, key, value, receiver);
                    if (ok && !Object.is(prev, value))
                        deps.get(t)?.get(key)?.forEach(f => f());
                    return ok
                }
            })
        }
        const state = watch({count: 1, get label() { return 'Items ' + this.count }});
        effect(() => rendered.push(state.label));
        state.count++;
        state.other = 4;
        state.count = 2;
        state.count += 3;
        print(rendered.join(', '))
        "#,
        "Items 1, Items 2, Items 5\n",
    )]);
}

#[test]
fn traps_and_receivers() {
    cases(&[
        (
            r#"
            let log = [], t = {get x(){return this.y}}, p = new Proxy(t, {
                get(t,k,r){log.push(typeof k + ':' + String(k)); return Reflect.get(t,k,r)},
                set(t,k,v,r){log.push('set'); return Reflect.set(t,k,v,r)},
                defineProperty(t,k,d){
                    log.push(Object.keys(d).join('/'));
                    return Reflect.defineProperty(t,k,d)
                }
            });
            p.y=8; p.y=9;
            print(p.x,p[4],p['a'+'b']);
            print(log.join(','));
            "#,
            "9 undefined undefined\nset,value/writable/enumerable/configurable,set,value,string:x,string:y,string:4,string:ab\n",
        ),
        (
            r#"
            let p = new Proxy({x:1},{
                ownKeys(){return ['x','virtual']},
                getOwnPropertyDescriptor(t,k){
                    return {configurable:true,enumerable:true,value:{k}}
                }
            });
            print(Object.keys(p).join(','),Object.getOwnPropertyDescriptor(p,'virtual').value.k);
            for(let k in p)print(k)
            "#,
            "x,virtual virtual\nx\nvirtual\n",
        ),
        (
            r#"
            let {proxy:p,revoke:r}=Proxy.revocable([4],{});
            print(Array.isArray(p),p[0],r(),r());
            try{Array.isArray(p)}catch(e){print(e.name)}
            "#,
            "true 4 undefined undefined\nTypeError\n",
        ),
        (
            r#"
            let p = new Proxy({},{
                getOwnPropertyDescriptor(){
                    return {get(){return 3},set(x){print(x)},configurable:true}
                }
            });
            let q = new Proxy(p, {getOwnPropertyDescriptor:Reflect.getOwnPropertyDescriptor});
            let d = Object.getOwnPropertyDescriptor(q,'value');
            d.set(d.get());
            let r=Proxy.revocable({x:7},{get get(){r.revoke();return Reflect.get}});
            print(r.proxy.x);
            "#,
            "3\n7\n",
        ),
        (
            r#"
            let s=Symbol(), p=new Proxy({},{
                ownKeys(){return [s,'3','2','x']},
                getOwnPropertyDescriptor(t,k){print(k);return {enumerable:true,configurable:true}},
                getPrototypeOf(){print('proto');return {x:1,y:2}}
            });
            print(Reflect.ownKeys(p)[0]===s);
            for(let k in p)print('key',k)
            "#,
            "true\n3\nkey 3\n2\nkey 2\nx\nkey x\nproto\nkey y\n",
        ),
    ]);
}

#[test]
fn trap_can_create_a_missing_name() {
    cases(&[(
        r#"
        let key='dynamic'+' name', t={};
        let p=new Proxy(t,{get get(){t[key]=7}});
        print(p[key]);
        let q=new Proxy({},{
            has(t,k){Object.defineProperty(t,k,{value:4});return false}
        });
        try{print(('another'+key) in q)}catch(e){print(e.name)}
        "#,
        "7\nTypeError\n",
    )]);
}

#[test]
fn large_array_like_keys() {
    cases(&[(
        r#"
        let p=new Proxy({length:4294967300},{
            has(t,k){print('has',typeof k,k);return false},
            deleteProperty(t,k){print('delete',typeof k,k);return true}
        });
        Array.prototype.copyWithin.call(p,4294967299,4294967298);
        Array.prototype.copyWithin.call(Object.create(p),4294967299,4294967298)
        "#,
        "has string 4294967298\ndelete string 4294967299\nhas string 4294967298\n",
    )]);
}

#[test]
fn invariants() {
    cases(&[
        (
            r#"
            let t=Object.freeze({x:0});
            let p=new Proxy(t,{
                get(){return -0},set(){return true},has(){return false},
                deleteProperty(){return true},ownKeys(){return []},
                getPrototypeOf(){return null},isExtensible(){return true}
            });
            for(let f of [()=>p.x,()=>p.x=1,()=> 'x' in p,()=>delete p.x,
                ()=>Object.keys(p),()=>Object.getPrototypeOf(p),()=>Object.isExtensible(p)])
                try{f()}catch(e){print(e.name)}
            "#,
            "TypeError\nTypeError\nTypeError\nTypeError\nTypeError\nTypeError\nTypeError\n",
        ),
        (
            r#"
            let t=Object.seal({x:0});
            let p=new Proxy(t,{defineProperty(){return true},
                getOwnPropertyDescriptor(){return {enumerable:true,value:0}},
                setPrototypeOf(){return true},ownKeys(){return ['x','x']}});
            for(let f of [()=>Object.freeze(p),()=>Object.hasOwn(p,'x'),
                ()=>Reflect.setPrototypeOf(p,null),()=>Reflect.ownKeys(p)])
                try{f()}catch(e){print(e.name)}
            "#,
            "TypeError\nTypeError\nTypeError\nTypeError\n",
        ),
    ]);
}

#[test]
fn bounded_recursion() {
    cases(&[(
        r#"
        let p = new Proxy({},{get(t,k,r){return r[k]}}), q = {};
        for(let i=0;i<100;i++)q=new Proxy(q,{});
        for(let f of [()=>p.x,()=>q.x,()=>Reflect.ownKeys(q)])
            try{f()}catch(e){print(e.name)}
        print(new Proxy({x:1},{}).x)
        "#,
        "RangeError\nRangeError\nRangeError\n1\n",
    )]);
}

#[test]
fn enumeration_retries_key_set_growth() {
    use super::run::{engine, Opts, TestHost};
    let (budget, mut e) = engine(Opts {
        verify: true,
        ..Opts::default()
    });
    let mut h = TestHost::default();
    let src = b"({a:1,b:2,c:3,d:4,e:5,f:6,g:7,h:8,i:9})";
    assert_eq!(
        e.run_script(&mut h, src, 100_000),
        Ok(crate::Outcome::Normal)
    );
    let it = e.for_in_start(&mut h, e.result().unwrap()).unwrap();
    let root = e.heap.root(it.into()).unwrap();
    for _ in 0..8 {
        assert!(e.for_in_next(&mut h, it).unwrap().is_some())
    }
    // The ninth name grows the shadow set. The dead string can pay for it.
    e.heap.alloc_str(&"x".repeat(4096)).unwrap();
    let held = budget.charge(budget.limit() - budget.used()).unwrap();
    let before = e.heap.stats().refusals;
    assert!(e.for_in_next(&mut h, it).unwrap().is_some());
    assert_eq!(e.heap.stats().refusals, before + 1);
    drop(held);
    assert_eq!(e.for_in_next(&mut h, it).unwrap(), None);
    e.heap.unroot(root).unwrap();
}

#[test]
fn key_set_growth_keeps_trap_order() {
    cases(&[(
        r#"
        let calls=0, visits=0, names=Array.from({length:100},(_,i)=>String(i));
        let p=new Proxy({},{
            ownKeys(){calls++;return names},
            getOwnPropertyDescriptor(t,k){visits++;return {enumerable:true,configurable:true}}
        });
        let count=0;
        for (let k in p) count++;
        print(count,calls,visits)
        "#,
        "100 1 100\n",
    )]);
}
