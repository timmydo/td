// Public controls only. No chooser handles, browser editors or paths
// enter this closure. The window separately admits a pending request.
((native,root,wrap,receiver,inputId,contains,constant,Event,initEvent,dispatch,
    Element,Input,lookup,edit,activationParent)=>{
    "use strict";
    const get=WeakMap.prototype.get,put=WeakMap.prototype.set,apply=Reflect.apply,
        create=Object.create,define=Object.defineProperty,describe=Object.getOwnPropertyDescriptor,
        setProto=Object.setPrototypeOf,string=String,lower=String.prototype.toLowerCase,
        Bad=TypeError,Limit=RangeError,Failure=DOMException,values=Array.prototype.values,
        well=String.prototype.toWellFormed,execute=RegExp.prototype.exec,
        integer=/^[\t\n\r\f ]*([+-]?[0-9]+)/;
    const custom=new WeakMap(),validities=new WeakMap(),validityOwners=new WeakMap(),
        collections=new WeakMap(),forms=new WeakMap(),submitting=new WeakMap();
    function list(){return setProto([],null);}
    function text(value){
        if(typeof value==="symbol")throw new Bad("Expected a string");
        return apply(well,string(value),[]);
    }
    function attr(id,key){return native("getAttribute",id,key);}
    function has(id,key){return attr(id,key)!==null;}
    function tag(id){
        return id!==null && native("namespaceURI",id)==="http://www.w3.org/1999/xhtml"
            ?native("localName",id):null;
    }
    function kind(id){
        const button=tag(id)==="button",name=attr(id,"type");
        return name===null?(button?"submit":"text"):apply(lower,name,[]);
    }
    function parent(id){return native("parentElement",id);}
    function owner(id){
        const name=attr(id,"form");
        if(name!==null){
            const found=name==="" || !contains(root,id)?null:native("id",root,name);
            return tag(found)==="form"?found:null;
        }
        for(let p=parent(id);p!==null;p=parent(p))if(tag(p)==="form")return p;
        return null;
    }
    function form(object){
        const id=receiver(object);
        if(tag(id)!=="form")throw new Bad("Expected a form");
        return id;
    }
    function control(object){
        const id=receiver(object),name=tag(id);
        if(name!=="input" && name!=="button")throw new Bad("Expected a form control");
        return id;
    }
    function barred(id,validation=true){
        if(has(id,"disabled"))return true;
        for(let child=id,p=parent(id);p!==null;child=p,p=parent(p)){
            const name=tag(p);
            if(validation && name==="datalist")return true;
            if(name!=="fieldset" || !has(p,"disabled"))continue;
            let legend=native("firstChild",p,1);
            while(legend!==null && tag(legend)!=="legend")legend=native("next",legend,1);
            if(legend!==child)return true;
        }
        return false;
    }
    function submit(id){
        const name=tag(id);
        if(name!=="input" && name!=="button")return false;
        const type=kind(id);
        return name==="button" ? type!=="button" && type!=="reset"
            : type==="submit" || type==="image";
    }
    function submitter(id,button){
        if(button===undefined || button===null)return null;
        const target=receiver(button);
        if(!submit(target))throw new Bad("Expected a submit button");
        if(owner(target)!==id){
            throw new Failure("Submitter does not belong to this form","NotFoundError");
        }
        return target;
    }
    function collect(object,button,add){
        const id=form(object), target=submitter(id,button);
        for(let i=0,n=native("formControls",id);i<n;i++){
            const field=native("formControl",id,i);
            if(barred(field))continue;
            const name=attr(field,"name"),type=kind(field);
            if(field===target && tag(field)==="input" && type==="image"){
                const prefix=name?name+".":"";
                add(prefix+"x","0");add(prefix+"y","0");
            }else if(name){
                if(field===target)add(name,attr(field,"value")??"");
                else if(tag(field)==="input"){
                    // Even the presence of a file chosen in the window
                    // stays private. Never consult a synthetic FileList.
                    if(type==="file")add(name,undefined);
                    else if(native("publicField",field) &&
                        (type!=="checkbox" || native("checked",field))){
                        add(name,native("value",field));
                    }
                }
            }
        }
    }
    // The tree lists the controls owner() gives a form.
    function controlAt(id,i){return wrap(native("formControl",id,i));}
    function controls(id){
        // Snapshot them before dispatching any invalid event.
        const result=list();
        for(let i=0,n=native("formControls",id);i<n;i++)result[i]=controlAt(id,i);
        return result;
    }
    function formOf(self){
        const object=apply(get,forms,[self]);
        if(!object)throw new Bad("Illegal invocation");
        return form(object);
    }
    function collection(self){return controls(formOf(self));}
    class HTMLFormControlsCollection {
        constructor(){throw new Bad("Illegal constructor");}
        get length(){return native("formControls",formOf(this));}
        item(i){return controlAt(formOf(this),i>>>0);}
        namedItem(key){
            const name=text(key),a=collection(this);
            if(name)for(let i=0;i<a.length;i++){
                const id=receiver(a[i]);
                if(attr(id,"name")===name || attr(id,"id")===name)return a[i];
            }
            return null;
        }
        [Symbol.iterator](){return apply(values,collection(this),[]);}
    }
    const ProxyType=Proxy,reflect=Reflect.get;
    function elements(object){
        form(object);
        let c=apply(get,collections,[object]);
        if(c)return c;
        c=new ProxyType(create(HTMLFormControlsCollection.prototype),{
            __proto__:null,get(target,key,r){
                if(typeof key==="string" && key.length<=10 && string(key>>>0)===key)
                    return controlAt(formOf(c),key>>>0)??undefined;
                if(key in target)return reflect(target,key,r);
                if(typeof key==="string"){
                    const a=collection(c);
                    for(let i=0;i<a.length;i++){
                        const id=receiver(a[i]);
                        if(attr(id,"name")===key || attr(id,"id")===key)return a[i];
                    }
                }
            }
        });
        apply(put,forms,[c,object]);
        apply(put,collections,[object,c]);
        return c;
    }
    function candidate(id){
        if(barred(id))return false;
        if(submit(id))return true;
        return native("publicField",id) && (kind(id)==="checkbox" || !has(id,"readonly"));
    }
    function missing(id){
        return native("publicField",id) && has(id,"required") && candidate(id)
            && (kind(id)==="checkbox"?!native("checked",id):native("value",id)==="");
    }
    function error(self){return apply(get,custom,[self])??"";}
    function lengthError(id,short){
        if(!native("editedText",id) || !candidate(id))return false;
        const raw=attr(id,short?"minlength":"maxlength");
        if(raw===null)return false;
        const digits=apply(execute,integer,[raw]);
        if(!digits)return false;
        const bound=+digits[1],n=native("value",id).length;
        return n!==0 && bound>=0 && (short?n<bound:n>bound);
    }
    function message(self,id){
        if(!candidate(id))return "";
        if(error(self))return error(self);
        if(missing(id))return kind(id)==="checkbox"?"check this box to go on":"fill out this field";
        if(lengthError(id,true))return "enter a longer value";
        if(lengthError(id,false))return "enter a shorter value";
        return "";
    }
    function validOwner(obj){
        const self=apply(get,validityOwners,[obj]);
        if(!self)throw new Bad("Illegal invocation");
        return self;
    }
    class ValidityState {
        constructor(){throw new Bad("Illegal constructor");}
        get valueMissing(){return missing(control(validOwner(this)));}
        get tooShort(){return lengthError(control(validOwner(this)),true);}
        get tooLong(){return lengthError(control(validOwner(this)),false);}
        get customError(){return error(validOwner(this))!=="";}
        get valid(){
            const target=validOwner(this);
            return !error(target) && !message(target,control(target));
        }
    }
    for(const key of ["typeMismatch","patternMismatch",
        "rangeUnderflow","rangeOverflow","stepMismatch","badInput"]){
        define(ValidityState.prototype,key,{configurable:true,enumerable:true,
            get(){validOwner(this);return false;}});
    }
    function check(self){
        if(!message(self,control(self)))return 0;
        return dispatch(self,new Event("invalid",{__proto__:null,cancelable:true}),true)?1:2;
    }
    function checkForm(id){
        const a=controls(id);
        // null means valid, false means every invalid event was canceled.
        let result=null;
        for(let i=0;i<a.length;i++){
            const name=tag(receiver(a[i]));
            if(name!=="input" && name!=="button")continue;
            const status=check(a[i]);
            if(!result && status)result=status===2?a[i]:false;
        }
        return result;
    }
    // A changed constructor prototype must not choose the receiver
    // of a trusted submit event during activation.
    class SubmitEvent {
        constructor(type,init=undefined){
            initEvent(this,arguments,false);
            const button=init?.submitter??null;
            if(button!==null)receiver(button);
            constant(this,"submitter",button);
        }
    }
    setProto(SubmitEvent.prototype,Event.prototype);
    setProto(SubmitEvent,Event);
    let clicking=false,requested=false,inSynthetic=false;
    const clicks=new WeakMap();
    function request(self,id,button,target,explicit){
        if(apply(get,submitting,[self]))return true;
        apply(put,submitting,[self,true]);
        try{
            if(!has(id,"novalidate") && (target===null || !has(target,"formnovalidate"))){
                const errors=checkForm(id);
                if(errors!==null){
                    if(!explicit && errors && !requested)native("reportInvalid",id,target,receiver(errors));
                    return true;
                }
            }
            const event=new SubmitEvent("submit",{__proto__:null,bubbles:true,cancelable:true,
                submitter:button??null});
            if(dispatch(self,event,true))return true;
            if(explicit && clicking && !inSynthetic && !requested){
                native("requestSubmit",id,target??-1);
                requested=true;
            }
            return false;
        }finally{apply(put,submitting,[self,false]);}
    }
    function blocked(id){
        for(let p=id;p!==null;p=activationParent(p)){
            if(native("kind",p)!==1)continue;
            const name=tag(p);
            if((name==="button" || name==="input" || name==="textarea" || name==="select" ||
                name==="option" || name==="optgroup") && barred(p,false))return true;
        }
        return false;
    }
    function synthetic(target,event,id=undefined){
        if(id!==undefined) {
            if(apply(get,clicks,[target]) || blocked(id))return;
            apply(put,clicks,[target,true]);
        }
        // A nested script dispatch cannot borrow a host click or the
        // authority to submit a form after a credential completes.
        const outer=inSynthetic;
        inSynthetic=true;
        try{return dispatch(target,event,false);}
        finally{
            inSynthetic=outer;
            if(id!==undefined)apply(put,clicks,[target,false]);
        }
    }
    function click(id,event,activation){
        if(blocked(id))return true;
        clicking=true;requested=false;
        try{
            if(event && (dispatch(wrap(id),event,true) || requested))return true;
            // Match a submit button on the uncancelled click path.
            for(let p=id;p!==null;p=activationParent(p)){
                if(native("kind",p)!==1)continue;
                if(activation!==undefined){
                    if(p!==activation)continue;
                }else{
                    const name=tag(p);
                    if(name==="select" || name==="textarea"
                        || ((name==="a" || name==="area") && has(p,"href")))return false;
                    if(name!=="button" && name!=="input")continue;
                }
                if(!submit(p))return false;
                const f=owner(p);
                if(f===null || barred(p))return false;
                return request(wrap(f),f,wrap(p),p,false) || requested;
            }
            return false;
        }finally{clicking=false;}
    }
    // One prompt per browser click. The host independently binds the RP
    // to the fetched origin and decides whether to offer the request.
    const Future=Promise;
    let prompt=null;
    function denied(){
        return new Failure("Credential unavailable","NotAllowedError");
    }
    function credential(createKey,options){
        return new Future((resolve,reject)=>{
            if(inSynthetic || !clicking || prompt || requested)throw denied();
            const key=options.publicKey;
            const rp=createKey?key.rp.id:key.rpId;
            const choice=createKey?key.authenticatorSelection:key;
            if(typeof rp!=="string" || choice.userVerification!=="required" ||
               key.timeout!==120000 || options.signal!==undefined ||
               options.mediation!==undefined || key.extensions!==undefined)throw denied();
            if(createKey){
                const params=key.pubKeyCredParams;
                if(params.length!==1 || params[0].type!=="public-key" || params[0].alg!==-7 ||
                   key.attestation!=="none" || choice.residentKey!=="required" ||
                   choice.authenticatorAttachment!==undefined || key.excludeCredentials!==undefined ||
                   key.user.name!=="Integrator" || key.user.displayName!=="Integrator")throw denied();
            }else if(key.allowCredentials!==undefined)throw denied();
            const challenge=key.challenge, handle=createKey?key.user.id:undefined;
            if(prompt || requested || !native("passkey",rp,challenge,createKey?1:0,handle))throw denied();
            prompt={__proto__:null,resolve,reject,createKey};
            requested=true;
        });
    }
    const credentials={
        create(options){return credential(true,options);},
        get(options){return credential(false,options);}
    };
    define(globalThis.navigator,"credentials",{__proto__:null,value:credentials,enumerable:true,configurable:true});
    function finish(clientDataJSON,authenticatorData,rawId,userHandle,signature){
        const p=prompt;
        if(!p)return false;
        prompt=null;
        if(!clientDataJSON){
            p.reject(denied());
        }else{
            const response=p.createKey
                ? {clientDataJSON,getAuthenticatorData(){return authenticatorData;}}
                : {clientDataJSON,authenticatorData,userHandle,signature};
            p.resolve({type:"public-key",rawId,response});
        }
        return false;
    }
    class HTMLFormElement extends Element {
        submit(){
            if(inSynthetic || !native("directSubmit",form(this)))throw denied();
        }
        get elements(){return elements(this);}
        get length(){return controls(form(this)).length;}
        get method(){return apply(lower,attr(form(this),"method")??"get",[]);}
        get action(){return attr(form(this),"action")??"";}
        get noValidate(){return has(form(this),"novalidate");}
        checkValidity(){return checkForm(form(this))===null;}
        reportValidity(){return checkForm(form(this))===null;}
        requestSubmit(button=undefined){
            const id=form(this),target=submitter(id,button);
            request(this,id,button,target,true);
        }
    }
    class HTMLButtonElement extends Element {
        get value(){return attr(control(this),"value")??"";}
    }
    class Constraints {
        get form(){return wrap(owner(control(this)));}
        get type(){return kind(control(this));}
        get name(){return attr(control(this),"name")??"";}
        get disabled(){return has(control(this),"disabled");}
        set disabled(value){
            const id=control(this);
            if(value)edit("setAttribute",id,"disabled","");
            else edit("removeAttribute",id,"disabled");
        }
        get required(){return has(control(this),"required");}
        get readOnly(){return has(control(this),"readonly");}
        get willValidate(){return candidate(control(this));}
        get validity(){
            control(this);
            let v=apply(get,validities,[this]);
            if(!v){
                v=create(ValidityState.prototype);
                apply(put,validities,[this,v]);
                apply(put,validityOwners,[v,this]);
            }
            return v;
        }
        get validationMessage(){return message(this,control(this));}
        setCustomValidity(message){
            control(this);
            if(!arguments.length)throw new Bad("Expected a message");
            apply(put,custom,[this,text(message)]);
        }
        checkValidity(){return !check(this);}
        reportValidity(){return !check(this);}
    }
    for(const key of Object.getOwnPropertyNames(Constraints.prototype)){
        if(key==="constructor")continue;
        const descriptor=describe(Constraints.prototype,key);
        descriptor.enumerable=true;
        define(Input.prototype,key,descriptor);
        define(HTMLButtonElement.prototype,key,descriptor);
    }

    // Script-created files only. The user's selection stays in td-web.
    const fileLists=new WeakMap(),assigned=new WeakMap(),transfers=new WeakMap(),stores=new WeakMap();
    function files(obj){
        const data=apply(get,fileLists,[obj]);
        if(!data)throw new Bad("Expected a FileList");
        return data;
    }
    class FileList {
        constructor(){throw new Bad("Illegal constructor");}
        get length(){return files(this).length;}
        item(i){return files(this)[i>>>0]??null;}
        [Symbol.iterator](){return apply(values,files(this),[]);}
    }
    function fileList(data){
        const obj=create(FileList.prototype);
        for(let i=0;i<data.length;i++)constant(obj,i,data[i]);
        apply(put,fileLists,[obj,data]);
        return obj;
    }
    function store(obj){
        const data=apply(get,stores,[obj]);
        if(!data)throw new Bad("Illegal invocation");
        return data;
    }
    class DataTransferItemList {
        constructor(){throw new Bad("Illegal constructor");}
        get length(){return store(this).length;}
        add(file){
            const a=store(this),blob=lookup(file);
            if(!blob || blob.name===undefined)throw new Bad("Expected a File");
            if(a.length>=256)throw new Limit("Too many files");
            a[a.length]=file;
            return {kind:"file",type:blob.type,getAsFile(){return file;}};
        }
        clear(){store(this).length=0;}
        remove(index){
            const i=index>>>0,a=store(this);
            if(i<a.length){
                for(let j=i+1;j<a.length;j++)a[j-1]=a[j];
                a.length--;
            }
        }
    }
    class DataTransfer {
        constructor(){
            const items=create(DataTransferItemList.prototype);
            apply(put,stores,[items,list()]);
            apply(put,transfers,[this,items]);
        }
        get items(){
            const items=apply(get,transfers,[this]);
            if(!items)throw new Bad("Illegal invocation");
            return items;
        }
        get files(){
            const a=store(apply(get,transfers,[this])),copy=list();
            for(let i=0;i<a.length;i++)copy[i]=a[i];
            return fileList(copy);
        }
    }
    function fileSelection(self){
        let result=apply(get,assigned,[self]);
        if(!result){result=fileList(list());apply(put,assigned,[self,result]);}
        return result;
    }
    define(Input.prototype,"files",{enumerable:true,configurable:true,
        get(){return kind(inputId(this))==="file"?fileSelection(this):null;},
        set(value){
            if(kind(inputId(this))!=="file" || value==null)return;
            files(value);
            apply(put,assigned,[this,value]);
        }});
    const value=describe(Input.prototype,"value");
    define(Input.prototype,"value",{enumerable:true,configurable:true,
        get(){
            if(kind(inputId(this))!=="file")return apply(value.get,this,[]);
            const f=files(fileSelection(this))[0];
            return f?"C:\\fakepath\\"+lookup(f).name:"";
        },
        set(v){
            if(kind(inputId(this))!=="file")return apply(value.set,this,[v]);
            if(v==null || text(v)==="")apply(put,assigned,[this,fileList(list())]);
        }});
    for(const type of [HTMLFormElement,HTMLButtonElement,HTMLFormControlsCollection,
        SubmitEvent,ValidityState,FileList,DataTransfer,DataTransferItemList]){
        define(type.prototype,Symbol.toStringTag,{value:type.name,configurable:true});
        define(globalThis,type.name,{value:type,writable:true,configurable:true});
    }
    return {__proto__:null,form:HTMLFormElement.prototype,button:HTMLButtonElement.prototype,click,synthetic,blocked,finish,collect};
})
