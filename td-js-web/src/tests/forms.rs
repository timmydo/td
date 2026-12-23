use super::*;

#[test]
fn form_script_can_disable_the_button_and_write_a_private_hidden_response() {
    let mut p = page("<form><input id=h type=HIDDEN value=old><button type=button id=b>Go</button><input id=p type=password value=private><input id=t></form>", false);
    run(
        &mut p,
        r#"
        const h=document.getElementById("h"), b=document.getElementById("b");
        const t=document.getElementById("t"), p=document.getElementById("p");
        b.disabled=true;
        if(!b.disabled || !b.hasAttribute("disabled"))throw 1;
        b.disabled=false;
        t.disabled=true;
        if(b.disabled || !t.disabled)throw 2;
        const observer=new MutationObserver(()=>{});
        observer.observe(h,{attributes:true,attributeOldValue:true});
        if(h.matches('[VALUE^="old"]') || document.querySelector('input[value="private"]'))throw 6;
        h.value="signed";
        const records=observer.takeRecords();
        if(records.length!==1 || records[0].oldValue!==null)throw 3;
        if(h.value!=="" || h.getAttribute("value")!==null)throw 4;
        p.value="attempt";
        let rejected=false;
        try{p.disabled=true;}catch{rejected=true;}
        if(!rejected || p.disabled)throw 5;
    "#,
    );
    let tree = p.snapshot(&Budget::new(4 << 20).unwrap()).unwrap();
    for (id, expected) in [("h", "signed"), ("p", "private")] {
        assert_eq!(
            tree.node(by_id(&tree, id))
                .unwrap()
                .element()
                .unwrap()
                .attribute("value"),
            Some(expected)
        );
    }
}

#[test]
fn disabled_buttons_suppress_clicks_on_their_contents() {
    let mut clock = Clock::default();
    let mut session = load(
        r#"<p id=x>.</p><button type=button id=b><span id=s>go</span></button>
        <fieldset disabled><button id=other>other</button></fieldset>
        <script>const b=document.getElementById("b");document.addEventListener("click",()=>{
        document.getElementById("x").textContent+="!";b.disabled=true;});</script>"#,
        &mut clock,
    )
    .unwrap()
    .unwrap();
    let tree = session.snapshot(&Budget::new(4 << 20).unwrap()).unwrap();
    for id in ["s", "s", "b", "other"] {
        session.click(&mut clock, by_id(&tree, id)).unwrap();
    }
    assert_timer_text(&mut session, ".!");
}

#[test]
fn composed_click_finds_the_light_submit_button() {
    let mut clock = Clock::default();
    let mut page = load(
        r#"<p id=x>.</p><form id=f><button id=b><span id=h></span>
        <a href="/other" id=link>other</a></button></form>
        <script>
        const root=document.getElementById('h').attachShadow({mode:'open'});
        root.innerHTML='<span id=target>send</span><input type=checkbox id=check>';
        document.getElementById('f').onsubmit=e=>{
            document.getElementById('x').textContent='canceled';
            e.preventDefault();
        };
        </script>"#,
        &mut clock,
    )
    .unwrap()
    .unwrap();
    let tree = page.snapshot(&Budget::new(4 << 20).unwrap()).unwrap();
    assert!(!page.click(&mut clock, by_id(&tree, "check")).unwrap());
    let link = by_id(&tree, "link");
    assert!(!page
        .click_with_activation(&mut clock, link, Some(link))
        .unwrap());
    assert!(!page.click_with_activation(&mut clock, link, None).unwrap());
    assert_timer_text(&mut page, ".");
    assert!(page
        .click_with_activation(&mut clock, link, Some(by_id(&tree, "b")))
        .unwrap());
    assert_timer_text(&mut page, "canceled");
    assert!(page.click(&mut clock, by_id(&tree, "target")).unwrap());
    assert_timer_text(&mut page, "canceled");
    assert_eq!(page.errors(), 0);
}

#[test]
fn submit_inputs_can_block_submission_with_a_custom_error() {
    let mut p = page("<form><input type=submit id=go></form>", false);
    run(
        &mut p,
        r#"
        const go=document.getElementById('go');
        let sent=false;
        go.form.onsubmit=()=>{sent=true};
        go.setCustomValidity("pending");
        if(go.checkValidity() || go.validity.valid || go.validationMessage!=="pending")throw 1;
        go.form.requestSubmit(go);
        if(sent)throw 2;
        go.setCustomValidity("");
        go.form.requestSubmit(go);
        if(!sent)throw 3;
    "#,
    );
}

#[test]
fn user_edits_validate_lengths_before_a_submit_click() {
    let mut h = Clock::default();
    let mut page = load(
        r#"
        <p id=x>.</p><form id=f><input id=q minlength=" +3!" maxlength=4 value=a>
        <button id=b>submit</button></form>
        <script>
            const q=document.getElementById("q"),f=q.form,x=document.getElementById("x");
            if(!q.validity.valid)throw 1;
            q.oninput=()=>x.textContent+=q.validity.tooShort?"S":q.validity.tooLong?"L":"V";
            q.oninvalid=()=>x.textContent+="I";
            f.onsubmit=e=>{
                if(e.submitter.id==="b")x.textContent+="!";
                q.value="a";
                if(!q.validity.valid)throw 2;
                return false;
            };
        </script>"#,
        &mut h,
    )
    .unwrap()
    .unwrap();
    let tree = page.snapshot(&Budget::new(4 << 20).unwrap()).unwrap();
    let q = by_id(&tree, "q");
    let b = by_id(&tree, "b");
    for (value, invalid) in [("a", true), ("abcde", true), ("😀a", false)] {
        assert!(!page.input(&mut h, q, Control::Text(value), None).unwrap());
        assert!(page.click(&mut h, b).unwrap());
        assert_eq!(
            page.take_submission(),
            invalid.then_some(FormRequest {
                form: by_id(&tree, "f"),
                button: Some(b),
                invalid: Some(q)
            })
        );
    }
    assert_timer_text(&mut page, ".SILIV!");
    assert_eq!(page.errors(), 0);
}

#[test]
fn form_ownership_validation_and_submit_events() {
    let mut p = page(
        r#"<form id=f><input id=q name=term type=search required>
      <fieldset disabled><input id=off required></fieldset>
      <button id=b>send</button></form>
      <input type=checkbox id=c required form=f><button id=bad>bad</button>"#,
        false,
    );
    run(
        &mut p,
        r#"
        const f=document.getElementById('f'), q=document.getElementById('q'),
            c=document.getElementById('c'), b=document.getElementById('b');
        if(!(f instanceof HTMLFormElement) || !(b instanceof HTMLButtonElement)
            || !(f instanceof HTMLElement) || !(b instanceof HTMLElement)
            || q.form!==f || c.form!==f || b.form!==f)throw 1;
        const list=f.elements;
        if(list!==f.elements || f.length!==4 || list.length!==4 || list.namedItem('term')!==q
            || list.q!==q || list[2]!==b || list.item(3)!==c || [...list][0]!==q) throw 2;
        let log='';
        f.addEventListener('invalid',e=>{log+=e.target.id;},true);
        c.oninvalid=()=>{log+='c'};
        const v=q.validity;
        if(!v.valueMissing || v.valid || !q.willValidate || !q.required || f.checkValidity()
            || log!=='qc' || !q.validationMessage || document.getElementById('off').willValidate)throw 3;
        q.value='live';c.checked=true;
        if(v.valueMissing || !v.valid || !f.reportValidity())throw 4;
        q.setCustomValidity('try another');
        if(!v.customError || q.validationMessage!=='try another' || f.reportValidity())throw 5;
        q.setCustomValidity('');
        f.onsubmit=e=>{
            if(e instanceof SubmitEvent && e.target===f && e.submitter===b &&
            e.bubbles && e.cancelable)log+='s';
            f.requestSubmit();
            e.preventDefault();
        };
        f.requestSubmit(b);
        if(log!=='qcqs')throw 6;
        c.remove();
        if(c.form!==null || list.length!==3)throw 8;
        let refused=0;
        const foreign=document.createElementNS('http://www.w3.org/2000/svg','button');
        f.appendChild(foreign);
        if(list.length!==3) throw 10;
        for(const item of [q, document.getElementById('bad'),foreign]){
            try{f.requestSubmit(item)}catch(e){refused++}
        }
        if(refused!==3)throw 7;
        q.remove();
        if(list.length!==2 || q.form!==null)throw 9;
    "#,
    );
    assert!(p.dom.submission.is_none());
}

#[test]
fn file_lists_include_only_synthetic_files_and_never_change_the_host() {
    let mut p = page(
        "<input type=file id=f value=secret><input type=password id=p value=secret><input id=q>",
        false,
    );
    run(
        &mut p,
        r#"
        const f=document.getElementById('f'),p=document.getElementById('p');
        if(f.value!=='' || f.getAttribute('value')!==null || p.value!=='' || p.files!==null ||
            !(f.files instanceof FileList) || f.files.length || f.files.item(0)!==null ||
            f.willValidate || p.willValidate) throw 1;
        const dt=new DataTransfer(),file=new File(['abc'],'one.txt',{type:'text/plain'});
        if(dt.items.add(file).getAsFile()!==file)throw 2;
        f.files=dt.files;dt.items.clear();
        if(dt.files.length || f.files[0]!==file || [...f.files][0]!==file ||
            f.files.item(0).size!==3 || f.value!=='C:\\fakepath\\one.txt')throw 3;
        f.value='';if(f.files.length!==0 || f.value!=='')throw 4;
        let caught=false;
        try{f.files=[file]}catch(e){caught=e instanceof TypeError}
        if(!caught)throw 5;
    "#,
    );
    assert!(!p.dirty());
}
