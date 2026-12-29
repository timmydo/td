use super::*;

#[test]
fn long_browser_address_counts_the_normalized_text() {
    let mut p = page("", false);
    run(
        &mut p,
        r##"
        const prefix="https://app.test/";
        const limit=prefix+"a".repeat(65536-prefix.length-6);
        if(new URL(limit+"é").href!==limit+"%C3%A9")throw 1;
        if(URL.canParse(limit+"éx"))throw 2;
        if(!URL.canParse(limit+"#12345") || URL.canParse(limit+"#123456"))throw 3;
        if(URL.canParse("https://"+"a.".repeat(127)+"a/"))throw 4;
    "##,
    );
}

#[test]
fn url_resolves_browser_references_and_preserves_empty_delimiters() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const u=new URL('../a b/%2e/c?q=π d#f #é',' HTTPS://Example.COM.:443/x/y?old#gone ');
        if(u.href!=='https://example.com/a%20b/c?q=%CF%80%20d#f%20#%C3%A9' ||
            u.origin!=='https://example.com' || u.protocol!=='https:' ||
            u.host!=='example.com' || u.hostname!==u.host || u.port!=='' ||
            u.pathname!=='/a%20b/c' || u.search!=='?q=%CF%80%20d' ||
            u.hash!=='#f%20#%C3%A9' || u.username!=='' || u.password!=='') throw 1;
        if(String(u)!==u.href || JSON.stringify(u)!==JSON.stringify(u.href)) throw 2;
        if(!URL.canParse('//other',u) || URL.parse('#z',u).href!==u.origin+u.pathname+u.search+'#z') throw 3;
        u.href='http://[::1]:81?#';
        if(u.hostname!=='[::1]' || u.host!=='[::1]:81' || u.port!=='81' ||
            u.href!=='http://[::1]:81/?#' || u.search || u.hash) throw 4;
        for (const bad of ['relative','file:///a','http://user:secret@site/',
            'https://site:65536','https://höst/','///site','https://a/'+ 'b'.repeat(65530)]) {
            if(URL.canParse(bad) || URL.parse(bad)!==null) throw 5;
            let failed=false;
            try {u.href=bad} catch(e) {failed=e instanceof TypeError}
            if(!failed || String(u)!=='http://[::1]:81/?#') throw 6;
        }
        if(URL.canParse('http://site','/base')) throw 7;
        let failed=false;
        try {new URL('javascript:alert()','https://site')} catch(e) {failed=e instanceof TypeError}
        if(!failed) throw 8;
        "#,
    );
}

#[test]
fn component_writes_link_live_params_and_keep_invalid_changes_atomic() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const u=new URL('http://host:88/a?z=~%20a&a=1#f'), p=u.searchParams;
        p.sort();
        if(u.href!=='http://host:88/a?a=1&z=%7E+a#f') throw 1;
        u.protocol='HTTPS'; u.host='EXAMPLE.org'; u.port='443'; u.hostname='[::1]';
        u.pathname='foo/../a?# '; u.search='?x= #'; u.hash='#a b';
        if(u.href!=='https://[::1]/a%3F%23%20?x=%20%23#a%20b' ||
           u.searchParams!==p || p.get('x')!==' #') throw 2;
        const before=u.href;
        u.protocol='file:'; u.hostname='host:23'; u.host='foo/a'; u.username='hi'; u.port='65536';
        if(u.href!==before) throw 3;
        u.href='https://site/?a&a=2#';
        if(u.searchParams!==p || p.size!==2 || p.get('a')!=='') throw 4;
        const it=p.values();
        if(it.next().value!=='') throw 5;
        u.search='??k=v&b=three';
        if(it.next().value!=='three' || p.get('?k')!=='v') throw 6;
        p.delete('?k'); p.delete('b');
        if(u.href!=='https://site/#') throw 7;
        let failed=false;
        try {p.append('x','a'.repeat(65536))} catch(e) {failed=e instanceof RangeError}
        if(!failed || p.size || u.href!=='https://site/#') throw 8;
        "#,
    );
}

#[test]
fn form_pairs_use_usv_strings_utf8_and_stable_order() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const p=new URLSearchParams('?x=1&&=a+b&x=2&flag&bad=%E2%82%41%zz&%2B=%00');
        if(p.size!==6 || p.get('')!=='a b' || p.get('flag')!=='' ||
           p.get('+')!=='\0' || p.get('bad')!=='�A%zz' || p.get('missing')!==null) throw 1;
        if(!p.has('x','2') || p.has('x','3') || p.getAll('x').join()!=='1,2') throw 2;
        p.delete('x',1); p.set('bad','-._*~ +%'); p.append('x','\ud800'); p.sort();
        if(String(p)!=='=a+b&%2B=%00&bad=-._*%7E+%2B%25&flag=&x=2&x=%EF%BF%BD') throw 3;
        p.set('x','new');
        if(p.getAll('x').join()!=='new' || p.size!==5) throw 4;
        const q=new URLSearchParams([['k','1'],['k',2],['🚀',true],['\uE000',0]]);
        q.sort();
        if([...q.keys()].join()!=='k,k,🚀,\uE000' || [...q.values()].join()!=='1,2,true,0') throw 5;
        const copy=new URLSearchParams(q); copy.delete('k');
        if(q.size!==4 || copy.size!==2 || q[Symbol.iterator]!==q.entries) throw 6;
        const t=new URLSearchParams({x:7,y:null}), context={}, seen=[];
        t.forEach(function(value,name,self) {
            if(this!==context || t!==self) throw 7;
            seen.push(name+value);
            if(name==='x') t.append('z','!');
        },context);
        if(seen.join()!=='x7,ynull,z!') throw 8;
        let fails=0;
        for(const f of [()=>new URLSearchParams([['x']]),()=>new URLSearchParams(['xy']),
            ()=>new URLSearchParams([['x','y','z']]),()=>q.append(1),
            ()=>q.get.call({}),()=>q.has(Symbol()),()=>URL.canParse()]) {
            try {f()} catch(e) {if(e instanceof TypeError) fails++}
        }
        if(fails!==7) throw 9;
        "#,
    );
}

#[test]
fn base_fragments_scheme_setters_record_keys_and_live_iterators() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const u=new URL("https://site:89/path#bad\\fragment");
        if(!URL.canParse("next",u) || URL.parse("next",u).href!=="https://site:89/next") throw 1;
        u.protocol=" http"; u.protocol="\0http"; u.port="\t";
        if(u.protocol!=="https:" || u.port!=="89") throw 2;
        u.protocol="\nhttp"; u.port="";
        if(u.protocol!=="http:" || u.port) throw 3;
        const p=new URLSearchParams({"\ud800":1, b:2, "\ud801":3});
        if(String(p)!=="%EF%BF%BD=3&b=2") throw 4;
        const it=p.keys();
        it.next(); it.next();
        if(!it.next().done) throw 5;
        p.append("c","4");
        if(it.next().value!=="c") throw 6;
        let long="a";
        for(let i=0;i<21;i++) long+=long;
        if(URL.canParse(long) || URL.parse("x",long)!==null) throw 7;
        let fails=0;
        try {p.append("x",long)} catch(e) {if(e instanceof RangeError) fails++}
        try {new URLSearchParams(long)} catch(e) {if(e instanceof RangeError) fails++}
        if(fails!==2 || p.size!==3) throw 8;
        "#,
    );
}

#[test]
fn parameters_survive_collection_and_bound_form_conversions() {
    let mut p = page("", true);
    run(
        &mut p,
        r#"
        const saved=new URL("https://site/?one=1").searchParams;
        const it=saved.entries();
        saved.append("two","2");
        "#,
    );
    run(
        &mut p,
        r#"
        const entry=it.next().value;
        entry[0]="modified";
        if(saved.get("one")!=="1" || it.next().value[1]!=="2") throw 1;
        const long="π".repeat(32769);
        let refused=0;
        try {new URLSearchParams(long)} catch(e) {if(e instanceof RangeError) refused++}
        try {saved.append("a",long)} catch(e) {if(e instanceof RangeError) refused++}
        if(refused!==2 || saved.size!==2) throw 2;
        "#,
    );
}

#[test]
fn binding_state_survives_coercion_and_modified_prototypes() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const u=new URL('https://site/?a=1'), p=u.searchParams;
        p.set({toString(){u.search='?z=1';return 'a'}},'2');
        if(u.search!=='?z=1&a=2') throw 1;
        const trap=()=>{throw 2};
        Object.defineProperty(Array.prototype,'0',{set:trap});
        Object.defineProperty(Object.prototype,'list',{set:trap});
        String.prototype.slice=String.prototype.indexOf=WeakMap.prototype.get=trap;
        Array.prototype.sort=Reflect.apply=trap;
        if(new URL('https://site/?y=z').searchParams.get('y')!=='z') throw 4;
        p.append('x','y'); p.sort(); u.pathname='\\changed';
        if(u.href!=='https://site/changed?a=2&x=y&z=1' || p.get('x')!=='y') throw 3;
        "#,
    );
}
