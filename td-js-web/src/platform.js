// Closed over the binding, before any page code runs.
((installBlobs,installGeometry,installForms) => (native, root, codec, installFetch, indexed, installSocket) => {
    "use strict";
    const window = globalThis, create = Object.create, stringify = String;
    const apply = Reflect.apply, BadReceiver = TypeError;
    const define = Object.defineProperty;
    const weakGet = WeakMap.prototype.get, weakSet = WeakMap.prototype.set;
    const slice = String.prototype.slice, states = new WeakMap();
    const Table=Map, wrappers=new Table(), setPrototype=Object.setPrototypeOf;
    const get=Map.prototype.get, put=Map.prototype.set, erase=Map.prototype.delete;
    function string(value) {
        if (typeof value === "symbol") throw new BadReceiver("Expected a string");
        return stringify(value);
    }
    function state(object, kind) {
        const s = apply(weakGet, states, [object]);
        if (!s || (kind && s.kind !== kind)) throw new BadReceiver("Illegal invocation");
        return s;
    }
    function register(object, id, kind, input=false, owner=null) {
        apply(weakSet, states, [object, {id, kind, input, owner, head:null, tail:null, tokens:null, handlers:null}]);
    }
    function receiver(object) {
        return state(object, Element).id;
    }
    function inputId(object) {
        const s=state(object, Element);
        if(!s.input) throw new BadReceiver("Expected an input");
        return s.id;
    }
    const svgURI="http://www.w3.org/2000/svg", htmlURI="http://www.w3.org/1999/xhtml";
    let forms=null;
    function wrap(id) {
        if (id === null) return null;
        let node=apply(get,wrappers,[id]);
        if (!node) {
            const type=native("kind",id);
            const kind=type===1 ? Element : type===3 ? Text : type===8 ? Comment
                : type===10 ? DocumentType : DocumentFragment;
            const input=kind===Element && native("isInput",id);
            const canvas=canvasEnabled && type===1 && native("canvas",id,"is");
            let proto=canvas ? CanvasElement.prototype : input ? HTMLInputElement.prototype : kind.prototype;
            if(type===1 && !canvas && !input) {
                const ns=native("namespaceURI",id);
                if(ns===svgURI)
                    proto=(svgTypes[native("localName",id)]||SVGElement).prototype;
                else if(ns===htmlURI){
                    const name=native("localName",id);
                    proto=name==="iframe"?HTMLIFrameElement.prototype:HTMLElement.prototype;
                    if(name==="details")proto=HTMLDetailsElement.prototype;
                    if(name==="template")proto=HTMLTemplateElement.prototype;
                    if(name==="script")proto=HTMLScriptElement.prototype;
                    if(name==="a")proto=HTMLAnchorElement.prototype;
                    if(name==="label")proto=HTMLLabelElement.prototype;
                    if(name==="img")proto=HTMLImageElement.prototype;
                    if(name==="source")proto=HTMLSourceElement.prototype;
                    if(htmlTypes[name])proto=htmlTypes[name].prototype;
                    if(forms && name==="form")proto=forms.form;
                    if(forms && name==="button")proto=forms.button;
                }
            }
            node=create(proto);
            register(node, id, kind, input);
            apply(put,wrappers,[id,node]);
        }
        return node;
    }

    // Only a scheduling hint. During collection, count wrappers back in
    // when they survive and report a lost last listener via sweep itself.
    let imageCount=0, trackingImages=false;
    function imageListener(s,delta) {
        if(s.id===null && s!==state(window))return;
        const before=imageCount;
        imageCount+=delta;
        if(!before || !imageCount)native("imageInterest",imageCount?1:0);
    }
    function imageWrapper(node,delta) {
        const s=state(node);
        for(let p=s.head;p;p=p.next)
            if(p.type==="load" || p.type==="error") imageCount+=delta;
    }

    const WeakTable=WeakMap, KeySet=Set, forKeys=Set.prototype.forEach;
    // Give the collector a private ephemeron per detached wrapper.
    // This frame must return before tracing so its temporary references
    // do not retain any of the groups.
    function weaken(pairs) {
        if(!pairs.length) return null;
        const groups=new Table(), weak=new WeakTable();
        trackingImages=imageCount!==0;
        let used=false;
        for(let i=0;i<pairs.length;i+=4) {
            const id=apply(charCode,pairs,[i])*512+apply(charCode,pairs,[i+1]);
            const node=apply(get,wrappers,[id]);
            if(!node) continue;
            if(imageCount) imageWrapper(node,-1);
            const root=apply(charCode,pairs,[i+2])*512+apply(charCode,pairs,[i+3]);
            let group=apply(get,groups,[root]);
            if(!group) {
                group=setPrototype([],null);
                apply(put,groups,[root,group]);
            }
            group[group.length]=node;
            apply(weakSet,weak,[node,group]);
            if(uiMask)countWrapper(node,-1);
            apply(erase,wrappers,[id]);
            used=true;
        }
        return used ? weak : null;
    }
    function collect() {
        const tracked=uiMask, weak=weaken(native("sweep",0));
        if(weak) {
            const live=new KeySet();
            native("sweep",1,weak,live);
            apply(forKeys,live,[node=>{
                if(trackingImages) imageWrapper(node,1);
                const id=nodeId(node);
                apply(put,wrappers,[id,node]);
                if(tracked)countWrapper(node,1);
                native("sweep",2,id);
            }]);
            if(trackingImages && !imageCount) native("sweep",4);
        }
        native("sweep",3,uiMask);
    }

    // A private, already fulfilled promise puts callbacks on the same FIFO
    // as promise reactions. Avoid page-installed species constructors.
    const tick=Promise.resolve(), then=Promise.prototype.then, evaluate=eval;
    Object.defineProperty(tick,"constructor",{value:undefined});
    window.queueMicrotask=callback=>{
        if(typeof callback!=="function") throw new BadReceiver("Expected a callback");
        apply(then,tick,[()=>{
            try { callback(); }
            catch(e) { native("error"); }
        }]);
    };

    // A deadline heap with indexed removal. Keep closures and argument
    // lists inside the realm. Only the next wakeup crosses to the host.
    const heap=Object.setPrototypeOf([],null), jobs=new Map();
    let lastId=0, order=0;
    function earlier(a,b) {
        return a.due<b.due || (a.due===b.due && a.order<b.order);
    }
    function place(i,job) {
        heap[i]=job;
        job.index=i;
    }
    function repair(i,job) {
        while(i>0) {
            const parent=(i-1)>>>1;
            if(!earlier(job,heap[parent])) break;
            place(i,heap[parent]);
            i=parent;
        }
        while(2*i+1<heap.length) {
            let child=2*i+1;
            if(child+1<heap.length && earlier(heap[child+1],heap[child])) child++;
            if(!earlier(heap[child],job)) break;
            place(i,heap[child]);
            i=child;
        }
        place(i,job);
        native("timerNext",heap[0].due);
    }
    function unlink(job) {
        const i=job.index;
        if(i<0) return;
        job.index=-1;
        const last=heap[heap.length-1];
        heap.length--;
        if(i<heap.length) repair(i,last);
        else native("timerNext",heap.length ? heap[0].due : -1);
    }
    function enqueue(job) {
        const nesting=native("timerLevel");
        const delay=nesting>5 && job.delay<4 ? 4 : job.delay;
        job.level=nesting+1;
        job.due=native("timerNow")+delay;
        job.order=++order;
        repair(heap.length,job);
    }
    function schedule(handler,delay,args,repeat) {
        if(typeof handler!=="function") handler=string(handler);
        delay=delay|0;
        if(delay<0) delay=0;
        do { lastId=lastId===2147483647 ? 1 : lastId+1; } while(apply(get,jobs,[lastId]));
        const job={handler,delay,args,repeat,id:lastId,level:0,due:0,order:0,index:-1};
        apply(put,jobs,[job.id,job]);
        enqueue(job);
        return job.id;
    }
    function clear(id) {
        id=id|0;
        const job=apply(get,jobs,[id]);
        if(!job) return;
        apply(erase,jobs,[id]);
        unlink(job);
    }
    function fireTimer() {
        const job=heap[0];
        unlink(job);
        if(!job.repeat) apply(erase,jobs,[job.id]);
        native("timerEnter",job.level);
        try {
            if(typeof job.handler==="function") apply(job.handler,window,job.args);
            else evaluate(job.handler);
        } catch(e) { native("error"); }
        if(job.repeat && apply(get,jobs,[job.id])===job) enqueue(job);
    }
    const methods={
        setTimeout(handler,delay=0,...args) {
            if(!arguments.length) throw new BadReceiver("Missing timer handler");
            return schedule(handler,delay,args,false);
        },
        setInterval(handler,delay=0,...args) {
            if(!arguments.length) throw new BadReceiver("Missing timer handler");
            return schedule(handler,delay,args,true);
        }
    };
    window.setTimeout=methods.setTimeout;
    window.setInterval=methods.setInterval;
    window.clearTimeout=id=>clear(id);
    window.clearInterval=id=>clear(id);

    // One private deadline per pending frame. Detach the batch before
    // invoking script so reentrant requests target the next frame.
    const frames=new Map();
    let nextFrame=null, lastFrameId=0;
    native("timerNow");
    const isFiniteNumber=Number.isFinite;
    const timeline=setPrototype([],null), sortTimes=Array.prototype.sort;
    function timing(self) {
        if(self!==performance) throw new BadReceiver("Illegal invocation");
    }
    function entries(name,type) {
        const result=setPrototype([],null);
        for(let i=0;i<timeline.length;i++) {
            const m=timeline[i];
            if((name===undefined || name===m.name) && (type===undefined || type===m.entryType))
                result[result.length]=m;
        }
        // Keep creation order for named endpoints, chronological order for queries.
        apply(sortTimes,result,[(a,b)=>a.startTime-b.startTime]);
        return setPrototype(result,arrayProto);
    }
    function clearTimes(type,name) {
        if(name!==undefined) name=string(name);
        let n=0;
        for(let i=0;i<timeline.length;i++) {
            const m=timeline[i];
            if(m.entryType!==type || (name!==undefined && m.name!==name)) timeline[n++]=m;
        }
        timeline.length=n;
    }
    function recordTime(name,type,start,duration,data) {
        const detail=data===undefined?null:cloneData(data);
        const m={};
        define(m,"name",{__proto__:null,value:name,enumerable:true});
        define(m,"entryType",{__proto__:null,value:type,enumerable:true});
        define(m,"startTime",{__proto__:null,value:start,enumerable:true});
        define(m,"duration",{__proto__:null,value:duration,enumerable:true});
        define(m,"detail",{__proto__:null,value:detail,enumerable:true});
        timeline[timeline.length]=m;
        return m;
    }
    function endpoint(value) {
        return value===undefined || typeof value==="number" ? value : string(value);
    }
    function timestamp(value) {
        if(typeof value==="number") {
            if(!isFiniteNumber(value) || value<0) throw new BadReceiver("Invalid timestamp");
            return value;
        }
        for(let i=timeline.length;i>0;) {
            const m=timeline[--i];
            if(m.entryType==="mark" && m.name===value) return m.startTime;
        }
        throw new Failure("Unknown mark","SyntaxError");
    }
    const performance={
        now(){timing(this);return native("timerNow");},
        mark(name,options=undefined){
            timing(this);
            if(!arguments.length) throw new BadReceiver("Expected a mark name");
            name=string(name);
            if(options!=null && typeof options!=="object" && typeof options!=="function")
                throw new BadReceiver("Expected mark options");
            const data=options?.detail, time=options?.startTime;
            const start=time===undefined ? native("timerNow") : timestamp(+time);
            return recordTime(name,"mark",start,0,data);
        },
        measure(name,options=undefined,endMark=undefined){
            timing(this);
            if(!arguments.length) throw new BadReceiver("Expected a measure name");
            name=string(name);
            let data,duration,start,end,hasOptions=false;
            if(options!=null && (typeof options==="object" || typeof options==="function")) {
                data=options.detail;
                duration=options.duration;
                if(duration!==undefined) {
                    duration=+duration;
                    if(!isFiniteNumber(duration)) throw new BadReceiver("Invalid duration");
                }
                end=endpoint(options.end);
                start=endpoint(options.start);
                hasOptions=start!==undefined || end!==undefined || duration!==undefined || data!==undefined;
            } else if(options!=null) start=string(options);
            if(endMark!==undefined) endMark=string(endMark);
            if(hasOptions && (endMark!==undefined || (start===undefined && end===undefined) ||
               (duration!==undefined && start!==undefined && end!==undefined)))
                throw new BadReceiver("Invalid measure options");
            if(endMark!==undefined) end=endMark;
            if(end!==undefined) end=timestamp(end);
            else if(duration===undefined) end=native("timerNow");
            if(start!==undefined) start=timestamp(start);
            if(duration!==undefined) {
                duration=timestamp(duration);
                if(end===undefined) end=start+duration;
                else start=end-duration;
            }
            if(start===undefined) start=0;
            return recordTime(name,"measure",start,end-start,data);
        },
        clearMarks(name=undefined){timing(this);clearTimes("mark",name);},
        clearMeasures(name=undefined){timing(this);clearTimes("measure",name);},
        clearResourceTimings(){timing(this);},
        getEntries(){timing(this);return entries();},
        getEntriesByName(name,type=undefined){
            timing(this);
            if(!arguments.length)throw new BadReceiver("Expected a name");
            return entries(string(name),type===undefined?undefined:string(type));
        },
        getEntriesByType(type){
            timing(this);
            if(!arguments.length)throw new BadReceiver("Expected a type");
            return entries(undefined,string(type));
        }
    };
    window.performance=performance;
    function dropFrame(entry) {
        const batch=entry.batch;
        if(entry.prev) entry.prev.next=entry.next;
        else batch.head=entry.next;
        if(entry.next) entry.next.prev=entry.prev;
        else batch.tail=entry.prev;
        apply(erase,frames,[entry.id]);
        if(!batch.head && nextFrame===batch) {
            unlink(batch);
            nextFrame=null;
        }
    }
    function paintFrame() {
        const batch=nextFrame, time=native("timerNow");
        nextFrame=null;
        while(batch.head) {
            const entry=batch.head;
            dropFrame(entry);
            try {apply(entry.callback,undefined,[time]);}
            catch(e) {native("error");}
        }
    }
    window.requestAnimationFrame=callback=>{
        if(typeof callback!=="function") throw new BadReceiver("Expected a callback");
        if(!nextFrame) {
            nextFrame={head:null,tail:null,handler:paintFrame,args:[],id:0,level:0,
                repeat:false,due:native("timerNow")+16,order:++order,index:-1};
            repair(heap.length,nextFrame);
        }
        do { lastFrameId=(lastFrameId+1)>>>0; }
        while(!lastFrameId || apply(get,frames,[lastFrameId]));
        const entry={callback,batch:nextFrame,id:lastFrameId,prev:nextFrame.tail,next:null};
        apply(put,frames,[entry.id,entry]);
        if(entry.prev) entry.prev.next=entry;
        else nextFrame.head=entry;
        nextFrame.tail=entry;
        return entry.id;
    };
    window.cancelAnimationFrame={
        cancelAnimationFrame(id) {
            if(!arguments.length) throw new BadReceiver("Missing frame id");
            const entry=apply(get,frames,[id>>>0]);
            if(entry) dropFrame(entry);
        }
    }.cancelAnimationFrame;

    // Bit order is UiKind's. A private count for each kind lets duplicate,
    // capture and once listeners share the same scheduling hint.
    const uiTypes=["keydown","keyup","click","mousedown","mouseup","mouseover","mouseout",
        "mouseenter","mouseleave","mousemove","pointerdown","pointerup","pointermove",
        "pointerover","pointerout","pointerenter","pointerleave","pointercancel",
        "wheel","scroll","focus","blur","focusin","focusout"];
    const uiBits=create(null), uiCounts=create(null);
    let uiMask=0;
    for(let i=0;i<uiTypes.length;i++) {
        uiBits[uiTypes[i]]=1<<i;
        uiCounts[uiTypes[i]]=0;
    }
    function countUI(s,p,delta,notify) {
        const bit=uiBits[p.type];
        if(!bit || (s.id===null && s!==state(window)) ||
           (p.handler && typeof p.callback!=="function"))return;
        const before=uiMask;
        uiCounts[p.type]+=delta;
        if(uiCounts[p.type])uiMask|=bit;
        else uiMask&=~bit;
        if(notify && before!==uiMask)native("uiInterest",uiMask);
    }
    // Detached wrappers can disappear without removeEventListener. Take
    // them out before tracing and restore only the survivors, then report
    // once through the sweep protocol.
    function countWrapper(node,delta) {
        const s=state(node);
        for(let p=s.head;p;p=p.next)countUI(s,p,delta,false);
    }

    let interest;
    function remove(s, entry) {
        if(entry.type==="load" || entry.type==="error") imageListener(s,-1);
        if (entry.previous) entry.previous.next = entry.next;
        else s.head = entry.next;
        if (entry.next) entry.next.previous = entry.previous;
        else s.tail = entry.previous;
        entry.removed = true;
        countUI(s,entry,-1,true);
        if(interest) interest(s,entry.type,false);
    }
    function listen(object, type, callback, options, add) {
        const s = state(object);
        if (s.kind === TokenList) throw new BadReceiver("Expected an event target");
        type = string(type);
        if (callback == null) return;
        if (typeof callback !== "function" && typeof callback !== "object")
            throw new BadReceiver("Expected a listener");
        const dict = options!==null && (typeof options==="object" || typeof options==="function");
        const capture = dict ? !!options.capture : !!options;
        const once = add && dict && !!options.once, passive = add && dict && !!options.passive;
        for (let p=s.head; p; p=p.next) {
            if (!p.handler && p.type===type && p.callback===callback && p.capture===capture) {
                if (!add) remove(s,p);
                return;
            }
        }
        if (!add) return;
        appendListener(s,type,callback,capture,once,passive,false);
    }
    function appendListener(s,type,callback,capture,once,passive,handler) {
        if(interest) interest(s,type,true);
        const entry = {type, callback, capture, once, passive, handler, previous:s.tail, next:null, removed:false};
        if(type==="load" || type==="error") imageListener(s,1);
        if (s.tail) s.tail.next=entry;
        else s.head=entry;
        s.tail=entry;
        countUI(s,entry,1,true);
        return entry;
    }
    class EventTarget {
        constructor() {register(this,null,EventTarget);}
        addEventListener(type, callback, options) { listen(this??window,type,callback,options,true); }
        removeEventListener(type, callback, options) { listen(this??window,type,callback,options,false); }
        dispatchEvent(event) {return !forms.synthetic(this??window,event);}
    }

    const events=new WeakMap(), Failure=DOMException;
    function eventState(event) {
        const s=apply(weakGet,events,[event]);
        if(!s) throw new BadReceiver("Expected an event");
        return s;
    }
    function constant(object,name,value) {
        const d=create(null);
        d.enumerable=true;
        d.value=value;
        define(object,name,d);
    }
    function trust() {return eventState(this).trusted;}
    function initEvent(event,args,custom) {
        if(!args.length) throw new BadReceiver("Expected an event type");
        const type=string(args[0]);
        const options=(args.length>1 ? args[1] : null) ?? create(null);
        if(typeof options!=="object" && typeof options!=="function")
            throw new BadReceiver("Expected event options");
        const s={
            type,bubbles:!!options.bubbles,cancelable:!!options.cancelable,composed:!!options.composed,
            ui:null,report:null,custom,detail:custom ? options.detail ?? null : null,
            target:null,current:null,phase:0,path:null,trusted:false,
            cancelled:false,passive:false,stop:false,immediate:false
        };
        apply(weakSet,events,[event,s]);
        define(event,"isTrusted",{__proto__:null,enumerable:true,get:trust});
        return options;
    }
    class Event {
        constructor(type) {initEvent(this,arguments,false);}
        get type() {return eventState(this).type;}
        get target() {return eventState(this).target;}
        get currentTarget() {return eventState(this).current;}
        get eventPhase() {return eventState(this).phase;}
        get bubbles() {return eventState(this).bubbles;}
        get cancelable() {return eventState(this).cancelable;}
        get composed() {return eventState(this).composed;}
        get defaultPrevented() {return eventState(this).cancelled;}
        composedPath() {
            const path=eventState(this).path, result=[];
            if(path) {
                const d=create(null);
                d.enumerable=d.configurable=d.writable=true;
                for(let i=0;i<path.length;i++) {
                    d.value=path[i];
                    define(result,i,d);
                }
            }
            return result;
        }
        preventDefault() {
            const s=eventState(this);
            if(!s.passive && s.cancelable) s.cancelled=true;
        }
        stopPropagation() {eventState(this).stop=true;}
        stopImmediatePropagation() {
            const s=eventState(this);
            s.stop=s.immediate=true;
        }
    }
    // Both constructors need a fresh receiver. A derived constructor's
    // super call could be redirected by changing its prototype.
    class CustomEvent {
        constructor(type) {initEvent(this,arguments,true);}
        get detail() {
            const s=eventState(this);
            if(!s.custom) throw new BadReceiver("Expected a custom event");
            return s.detail;
        }
    }

    Object.setPrototypeOf(CustomEvent.prototype,Event.prototype);
    Object.setPrototypeOf(CustomEvent,Event);

    const wellFormed=String.prototype.toWellFormed;
    function errorFields(event) {
        const fields=eventState(event).report;
        if(!fields) throw new BadReceiver("Expected an error event");
        return fields;
    }
    class ErrorEvent {
        constructor(type) {
            const options=initEvent(this,arguments,false);
            const colno=options.colno>>>0, error=options.error, filename=options.filename;
            const file=filename===undefined?"":apply(wellFormed,string(filename),[]);
            const lineno=options.lineno>>>0, message=options.message;
            eventState(this).report={__proto__:null,colno,lineno,filename:file,
                error:error===undefined?null:error,message:message===undefined?"":string(message)};
        }
        get message(){return errorFields(this).message;}
        get filename(){return errorFields(this).filename;}
        get lineno(){return errorFields(this).lineno;}
        get colno(){return errorFields(this).colno;}
        get error(){return errorFields(this).error;}
    }
    setPrototype(ErrorEvent.prototype,Event.prototype);
    setPrototype(ErrorEvent,Event);

    let reporting=false;
    window.reportError=({
        reportError(value) {
            if((this??window)!==window || !arguments.length) throw new BadReceiver("Expected an error");
            if(reporting) {native("error");return;}
            reporting=true;
            try {
                let message="Script error.";
                try {message=stringify(value);} catch {}
                const event=new ErrorEvent("error",{__proto__:null,message,cancelable:true});
                errorFields(event).error=value;
                if(!dispatch(window,event,true)) native("error");
            } finally {reporting=false;}
        }
    }).reportError;

    // Like CustomEvent these are base constructors, even when the public
    // prototype chain is changed. Only the browser calls dispatch with trust.
    class UIEvent {constructor(type){initUI(this,arguments,UIEvent);}}
    class KeyboardEvent {constructor(type){initUI(this,arguments,KeyboardEvent);}}
    class MouseEvent {constructor(type){initUI(this,arguments,MouseEvent);}}
    class PointerEvent {constructor(type){initUI(this,arguments,PointerEvent);}}
    class WheelEvent {constructor(type){initUI(this,arguments,WheelEvent);}}
    class FocusEvent {constructor(type){initUI(this,arguments,FocusEvent);}}

    function initUI(event,args,kind) {
        const o=initEvent(event,args,false);
        const d={__proto__:null,kind,view:o.view??null,detail:o.detail|0};
        eventState(event).ui=d;
        if(kind===UIEvent)return;
        if(kind!==KeyboardEvent)d.relatedTarget=o.relatedTarget??null;
        if(kind===FocusEvent)return;
        d.shiftKey=!!o.shiftKey;
        d.ctrlKey=!!o.ctrlKey;
        d.altKey=!!o.altKey;
        d.metaKey=!!o.metaKey;
        if(kind===KeyboardEvent) {
            const key=o.key, code=o.code;
            d.key=key===undefined?"":string(key);
            d.code=code===undefined?"":string(code);
            d.location=o.location>>>0;
            d.repeat=!!o.repeat;
            d.isComposing=!!o.isComposing;
            return;
        }
        d.x=d.clientX=+(o.clientX??0);
        d.y=d.clientY=+(o.clientY??0);
        d.pageX=d.x;
        d.pageY=d.y;
        d.screenX=+(o.screenX??0);
        d.screenY=+(o.screenY??0);
        d.button=o.button<<16>>16;
        d.buttons=o.buttons&65535;
        if(kind===PointerEvent) {
            d.pointerId=o.pointerId|0;
            const pointerType=o.pointerType;
            d.pointerType=pointerType===undefined?"":string(pointerType);
            d.isPrimary=!!o.isPrimary;
            d.pressure=+(o.pressure??0);
            d.width=+(o.width??1);
            d.height=+(o.height??1);
        } else if(kind===WheelEvent) {
            d.deltaX=+(o.deltaX??0);
            d.deltaY=+(o.deltaY??0);
            d.deltaZ=+(o.deltaZ??0);
            d.deltaMode=o.deltaMode>>>0;
        }
    }
    function uiData(event,kind) {
        const d=eventState(event).ui;
        if(d && (d.kind===kind || kind===UIEvent ||
            kind===MouseEvent && (d.kind===WheelEvent || d.kind===PointerEvent)))return d;
        throw new BadReceiver("Wrong UI event");
    }
    function exposeUI(name,kind,parent,properties) {
        setPrototype(kind.prototype,parent.prototype);
        setPrototype(kind,parent);
        define(window,name,{value:kind,writable:true,configurable:true});
        for(const prop of properties) {
            define(kind.prototype,prop,{enumerable:true,configurable:true,
                get(){return uiData(this,kind)[prop];}
            });
        }
    }
    const modifiers=["shiftKey","ctrlKey","altKey","metaKey"];
    exposeUI("UIEvent",UIEvent,Event,["view","detail"]);
    exposeUI("FocusEvent",FocusEvent,UIEvent,["relatedTarget"]);
    exposeUI("KeyboardEvent",KeyboardEvent,UIEvent,["key","code","location","repeat","isComposing",...modifiers]);
    exposeUI("MouseEvent",MouseEvent,UIEvent,["x","y","clientX","clientY","pageX","pageY",
        "screenX","screenY","button","buttons","relatedTarget",...modifiers]);
    exposeUI("PointerEvent",PointerEvent,MouseEvent,["pointerId","pointerType","isPrimary","pressure","width","height"]);
    exposeUI("WheelEvent",WheelEvent,MouseEvent,["deltaX","deltaY","deltaZ","deltaMode"]);
    for(const obj of [WheelEvent,WheelEvent.prototype]) {
        constant(obj,"DOM_DELTA_PIXEL",0);
        constant(obj,"DOM_DELTA_LINE",1);
        constant(obj,"DOM_DELTA_PAGE",2);
    }
    for(const obj of [KeyboardEvent,KeyboardEvent.prototype]) {
        constant(obj,"DOM_KEY_LOCATION_STANDARD",0);
        constant(obj,"DOM_KEY_LOCATION_LEFT",1);
        constant(obj,"DOM_KEY_LOCATION_RIGHT",2);
        constant(obj,"DOM_KEY_LOCATION_NUMPAD",3);
    }

    function hostUI(type,key,code,flags,clientY,pageX,pageY,button,buttons,deltaX,deltaY,target) {
        if(type==="scroll")return new Event(type,{__proto__:null,bubbles:target===root});
        const options={__proto__:null,bubbles:true,cancelable:true,composed:true,view:window,
            shiftKey:!!(flags&1),ctrlKey:!!(flags&2),altKey:!!(flags&4),metaKey:!!(flags&8)};
        if(type==="keydown" || type==="keyup") {
            options.key=key;
            options.code=code;
            options.repeat=!!(flags&16);
            return new KeyboardEvent(type,options);
        }
        if(type==="focus" || type==="blur" || type==="focusin" || type==="focusout") {
            options.bubbles=type==="focusin" || type==="focusout";
            options.cancelable=false;
            return new FocusEvent(type,options);
        }
        options.clientX=code;
        options.clientY=clientY;
        options.button=button;
        options.buttons=buttons;
        if(type==="mouseenter" || type==="mouseleave" || type==="pointerenter" || type==="pointerleave")
            options.bubbles=options.cancelable=options.composed=false;
        if(type==="pointercancel")options.cancelable=false;
        if(type==="click" || type==="mousedown" || type==="mouseup")options.detail=1;
        let event;
        if(type==="wheel") {
            options.cancelable=false;
            options.deltaX=deltaX;
            options.deltaY=deltaY;
            options.deltaMode=1;
            event=new WheelEvent(type,options);
        } else if(type==="click" || type[0]==="p") {
            options.pointerId=1;
            options.pointerType="mouse";
            options.isPrimary=true;
            options.pressure=buttons ? .5 : 0;
            event=new PointerEvent(type,options);
        } else event=new MouseEvent(type,options);
        const d=eventState(event).ui;
        d.pageX=pageX??d.clientX;
        d.pageY=pageY??d.clientY;
        return event;
    }


    // Preserve insertion order, including for tokens that look like indices.
    function space(c) {
        return c===" " || c==="\t" || c==="\n" || c==="\r" || c==="\f";
    }
    function tokens(list, op, args, force) {
        const id=state(list,TokenList).id, add=create(null), remove=create(null);
        let token;
        for(let i=0;i<args.length;i++)args[i]=string(args[i]);
        if(op==="replace"&&(!args[0]||!args[1]))throw new Failure("Empty class token","SyntaxError");
        for (let i=0; i<args.length; i++) {
            token=args[i];
            if (op!=="contains") {
                if (!token) throw new Failure("Empty class token","SyntaxError");
                for (let j=0; j<token.length; j++)
                    if (space(token[j])) throw new Failure("Whitespace in class token","InvalidCharacterError");
            }
            if (op==="remove") remove[token]=true;
        }
        const original=native("getAttribute",id,"class"), value=original ?? "";
        let result="", found=false;
        function append(word) {
            if (add[word] || remove[word]) return;
            add[word]=true;
            result+=(result?" ":"")+word;
        }
        for (let at=0; at<value.length;) {
            if (space(value[at])) {at++;continue}
            const start=at++;
            while (at<value.length && !space(value[at])) at++;
            const word=apply(slice,value,[start,at]);
            if (op==="replace" && word===args[0]) {
                found=true;
                append(args[1]);
                continue;
            }
            if (op!=="replace" && word===token) {
                found=true;
                if (op==="toggle" && !force) continue;
            }
            append(word);
        }
        if (op==="contains" || (op==="replace" && !found)) return found;
        if (op==="toggle") {
            if (force!==undefined && !!force===found) return found;
            if (!found) append(token);
        }
        if (op==="add") for (let i=0; i<args.length; i++) append(args[i]);
        if (original!==null || result) edit("setAttribute",id,"class",result);
        if (op==="toggle") return !found;
        if (op==="replace") return true;
    }
    const classCache=new WeakTable(), joinParts=Array.prototype.join;
    function foldAscii(word) {
        const letters=nullArray([],null);
        for(let j=0;j<word.length;j++){
            const c=apply(charCode,word,[j]);
            letters[j]=c>=65&&c<=90?characterOf(c+32):word[j];
        }
        return apply(joinParts,letters,[""]);
    }
    function classWords(value,fold) {
        const seen=create(null), words=nullArray([],null);
        for(let i=0;i<value.length;) {
            if(space(value[i])) {i++;continue;}
            const start=i++;
            while(i<value.length && !space(value[i]))i++;
            let word=apply(slice,value,[start,i]);
            if(fold)word=foldAscii(word);
            if(!seen[word]) {
                seen[word]=true;
                words[words.length]=word;
            }
        }
        return {__proto__:null,words,seen};
    }
    function tokenWords(list){
        const id=state(list,TokenList).id, version=native("classEdits");
        let cache=apply(weakGet,classCache,[list]);
        if(!cache||cache.version!==version){
            const words=classWords(native("getAttribute",id,"class")??"",false).words;
            cache={__proto__:null,version,words};
            apply(weakSet,classCache,[list,cache]);
        }
        return cache.words;
    }
    class TokenList {
        constructor() {throw new BadReceiver("Illegal constructor");}
        get length(){return tokenWords(this).length;}
        item(index){
            if(!arguments.length) throw new BadReceiver("Expected an index");
            index=index>>>0;
            return tokenWords(this)[index]??null;
        }
        replace(oldToken,newToken){
            if(arguments.length<2) throw new BadReceiver("Expected two tokens");
            return tokens(this,"replace",[oldToken,newToken]);
        }
        contains(token) {
            if(!arguments.length)throw new BadReceiver("Expected a token");
            return tokens(this,"contains",[token]);
        }
        add(...words) {tokens(this,"add",words);}
        remove(...words) {tokens(this,"remove",words);}
        toggle(word,force) {
            if(!arguments.length)throw new BadReceiver("Expected a token");
            return tokens(this,"toggle",[word],force);
        }
        get value() {return native("getAttribute",state(this,TokenList).id,"class") ?? "";}
        set value(v) {edit("setAttribute",state(this,TokenList).id,"class",string(v));}
        toString() {return this.value;}
    }
    const listLengths=new WeakMap();
    const charCode=String.prototype.charCodeAt;
    function lengthOf(list) {
        const n=apply(weakGet,listLengths,[list]);
        if (n===undefined) return tagState(list,true).length/2;
        return n;
    }
    class NodeList {
        constructor() {throw new BadReceiver("Illegal constructor");}
        get length() {return lengthOf(this);}
        item(index) {
            if(!arguments.length) throw new BadReceiver("Expected an index");
            index=index>>>0;
            return index<lengthOf(this) ? this[index] : null;
        }
    }
    // Web IDL value iterables use these exact Array methods.
    NodeList.prototype.forEach=Array.prototype.forEach;
    NodeList.prototype.keys=Array.prototype.keys;
    NodeList.prototype.values=Array.prototype.values;
    NodeList.prototype.entries=Array.prototype.entries;
    define(NodeList.prototype,Symbol.iterator,{
        value:Array.prototype.values,writable:true,configurable:true
    });
    function select(op,id,args) {
        if(!args.length) throw new BadReceiver("Expected a selector");
        const result=native(op,id,string(args[0]));
        if(result===undefined) throw new Failure("Invalid selector","SyntaxError");
        if(op==="matches") return result;
        if(op!=="all") return wrap(result);
        const list=create(NodeList.prototype), descriptor=create(null);
        descriptor.enumerable=true;
        for(let i=0; i<result.length; i+=2) {
            const slot=apply(charCode,result,[i])*512+apply(charCode,result,[i+1]);
            descriptor.value=wrap(slot);
            define(list,i/2,descriptor);
        }
        apply(weakSet,listLengths,[list,result.length/2]);
        return list;
    }
    const tagLists=new WeakMap(), tagIterator=Array.prototype.values;
    function memberSlots(s) {
        const owner=nodeId(s.owner);
        if(s.mode==="tags")return native("tags",owner,s.name);
        if(s.mode==="children"||s.mode==="childNodes")return native(s.mode,owner);
        const classes=s.mode==="class", fold=classes&&native("quirks");
        const wanted=classes?classWords(s.name,fold).words:null;
        if(classes&&!wanted.length)return "";
        const all=native("tags",owner,"*"), parts=nullArray([],null);
        candidates: for(let i=0;i<all.length;i+=2) {
            const id=tagId(all,i/2);
            if(classes) {
                const value=native("getAttribute",id,"class");
                if(!value) continue;
                const have=classWords(value,fold).seen;
                for(let j=0;j<wanted.length;j++)if(!have[wanted[j]])continue candidates;
            } else if(native("namespaceURI",id)!==htmlURI||native("getAttribute",id,"name")!==s.name)continue;
            parts[parts.length]=apply(slice,all,[i,i+2]);
        }
        return apply(joinParts,parts,[""]);
    }
    function tagState(list,nodes=false) {
        const s=apply(weakGet,tagLists,[list]);
        if(!s||s.nodes!==nodes) throw new BadReceiver("Illegal invocation");
        const moves=native("moves"), edits=s.mode==="class"?native("classEdits"):
            s.mode==="name"?native("nameEdits"):0;
        if(s.moves!==moves||s.edits!==edits) {
            s.slots=memberSlots(s);
            s.moves=moves;
            s.edits=edits;
        }
        return s.slots;
    }
    function tagId(slots,i) {
        const at=i*2;
        return at>=slots.length ? null :
            apply(charCode,slots,[at])*512+apply(charCode,slots,[at+1]);
    }
    function tagAt(slots,i) {return wrap(tagId(slots,i));}
    function tagNamed(slots,key) {
        if(key) for(let i=0;i<slots.length/2;i++) {
            const id=tagId(slots,i);
            if(native("getAttribute",id,"id")===key ||
               (native("namespaceURI",id)===htmlURI && native("getAttribute",id,"name")===key)) return wrap(id);
        }
        return null;
    }
    class HTMLCollection {
        constructor(){throw new BadReceiver("Illegal constructor");}
        get length(){return tagState(this).length/2;}
        item(index){
            if(!arguments.length) throw new BadReceiver("Expected an index");
            index=index>>>0;
            return tagAt(tagState(this),index);
        }
        namedItem(key){
            if(!arguments.length) throw new BadReceiver("Expected a name");
            key=string(key);
            return tagNamed(tagState(this),key);
        }
        [Symbol.iterator](){return apply(tagIterator,this,[]);}
    }
    const elementChildren=new WeakTable(), nodeChildren=new WeakTable();
    function childList(owner,mode) {
        if(mode==="children")parentId(owner);else nodeId(owner);
        const table=mode==="children"?elementChildren:nodeChildren;
        let list=apply(weakGet,table,[owner]);
        if(!list) {
            list=tags(owner,null,mode);
            apply(weakSet,table,[owner,list]);
        }
        return list;
    }
    function listIndex(k) {
        return typeof k==="string" && k.length<=10 && stringify(k>>>0)===k && k!=="4294967295";
    }
    const classResults=new WeakTable(), nameResults=new WeakTable();
    function tags(owner,args,mode="tags") {
        if(args!==null&&!args.length) throw new BadReceiver("Expected a name");
        const name=args===null?"":string(args[0]), nodes=mode==="childNodes"||mode==="name";
        const cache=mode==="class"?classResults:mode==="name"?nameResults:null;
        if(cache){
            const ref=apply(weakGet,cache,[owner]), held=ref&&apply(deref,ref,[]);
            if(held&&apply(weakGet,tagLists,[held]).name===name)return held;
        }
        function read(k) {
            if(listIndex(k)) return tagAt(tagState(list,nodes),k>>>0);
            if(!nodes&&typeof k==="string") return tagNamed(tagState(list),k);
        }
        const list=new ProxyType(create(nodes?NodeList.prototype:HTMLCollection.prototype),{
            __proto__:null,
            get(t,k,r){return k in t ? readProp(t,k,r) : read(k)??undefined;},
            has(t,k){return k in t || read(k)!=null;},
            defineProperty(t,k,d){return !listIndex(k) && defineProp(t,k,d);}
        });
        apply(weakSet,tagLists,[list,{__proto__:null,owner,name,mode,nodes,moves:null,edits:null,slots:""}]);
        if(cache)apply(weakSet,cache,[owner,new Ref(list)]);
        return list;
    }
    function isNode(s) {
        return s && (s.kind===Element || s.kind===Document || s.kind===Text ||
            s.kind===Comment || s.kind===DocumentType || s.kind===DocumentFragment);
    }
    function nodeState(object) {
        const s=state(object);
        if(!isNode(s)) throw new BadReceiver("Expected a node");
        return s;
    }
    function nodeId(object) {
        return nodeState(object).id;
    }
    function parentId(object) {
        const s=nodeState(object);
        if(s.kind!==Document && s.kind!==Element && s.kind!==DocumentFragment)
            throw new BadReceiver("Expected a parent node");
        return s.id;
    }
    function character(s) {
        return s.kind===Text || s.kind===Comment;
    }
    function dataId(object) {
        const s=nodeState(object);
        if(!character(s)) throw new BadReceiver("Expected character data");
        return s.id;
    }
    function contains(id,child) {
        return child!==null && native("contains",child,id);
    }
    const shadowHosts=new WeakTable(), shadowRoots=new WeakTable();
    function shadowHost(id) {
        const wrapper=apply(get,wrappers,[id]);
        return wrapper && apply(weakGet,shadowHosts,[wrapper]);
    }
    function treeRoot(id,composed) {
        for(;;) {
            const top=native("treeRoot",id);
            const host=composed && shadowHost(top);
            if(!host)return top;
            id=receiver(host);
        }
    }
    function connectedNode(id) {return treeRoot(id,true)===root;}
    function childId(node) {
        const s=nodeState(node);
        if(s.kind===Document || apply(weakGet,shadowHosts,[node]))
            throw new Failure("Cannot insert a document or shadow root","HierarchyRequestError");
        return s.id;
    }
    function detach(id) {
        const parent=native("parent",id);
        if(parent!==null) edit("remove",parent,id);
    }
    function copyNode(source,deep,target){
        const s=nodeState(source), id=s.id;
        if(s.kind===Document||apply(weakGet,shadowHosts,[source]))
            throw new Failure("Unsupported node copy","NotSupportedError");
        const doc=target||nodeDocument(id);
        const copy=native("copyNode",id,deep?1:0), node=createdIn(doc,copy);
        if(defined && doc===document)upgradeTree(copy);
        return node;
    }
    class Node extends EventTarget {
        constructor() {throw new BadReceiver("Illegal constructor");}
        get ownerDocument() {
            const s=nodeState(this);
            return s.kind===Document?null:nodeDocument(s.id);
        }
        cloneNode(deep=false){return copyNode(this,deep);}
        get nodeType() {const s=nodeState(this);return s.kind===Document?9:native("kind",s.id);}
        getRootNode(options=undefined) {
            const id=nodeId(this);
            let composed=false;
            if(options!=null) {
                if(typeof options!=="object" && typeof options!=="function")
                    throw new BadReceiver("Expected root options");
                composed=!!options.composed;
            }
            return wrap(treeRoot(id,composed));
        }
        get nodeName() {const s=nodeState(this);return s.kind===Document?"#document":native("name",s.id);}
        get nodeValue() {
            const s=nodeState(this);
            return character(s) ? native("text",s.id) : null;
        }
        set nodeValue(value) {
            const s=nodeState(this), data=value==null?"":string(value);
            if(character(s)) edit("setText",s.id,data);
        }
        get textContent() {
            const s=nodeState(this);
            return s.kind===Document?null:native("text",s.id);
        }
        set textContent(value) {
            const s=nodeState(this), text=value==null?"":string(value);
            if(s.kind!==Document)edit("setText",s.id,text);
        }
        get childNodes(){return childList(this,"childNodes");}
        get parentNode() {return wrap(native("parent",nodeId(this)));}
        get parentElement() {return wrap(native("parentElement",nodeId(this)));}
        get firstChild() {return wrap(native("firstChild",nodeId(this),0));}
        get lastChild() {return wrap(native("lastChild",nodeId(this),0));}
        get previousSibling() {return wrap(native("previous",nodeId(this),0));}
        get nextSibling() {return wrap(native("next",nodeId(this),0));}
        get isConnected() {
            const top=treeRoot(nodeId(this),true);
            if(top===root)return true;
            const wrapper=hasInert && apply(get,wrappers,[top]);
            return !!wrapper && nodeState(wrapper).kind===Document;
        }
        contains(node) {
            const id=nodeId(this);
            if(!arguments.length) throw new BadReceiver("Expected a node");
            return node!=null && contains(id,nodeId(node));
        }
        appendChild(node) {
            edit("insert",nodeId(this),childId(node),-1);
            return node;
        }
        insertBefore(node,reference) {
            const id=nodeId(this);
            if(arguments.length<2) throw new BadReceiver("Expected a reference node");
            edit("insert",id,childId(node),reference==null?-1:nodeId(reference));
            return node;
        }
        replaceChild(node,child) {
            const id=nodeId(this);
            edit("replaceChild",id,1,childId(node),nodeId(child));
            return child;
        }
        removeChild(node) {
            edit("remove",nodeId(this),nodeId(node));
            return node;
        }
    }
    class CharacterData extends Node {
        remove() {detach(dataId(this));}
        get previousElementSibling() {return wrap(native("previous",dataId(this),1));}
        get nextElementSibling() {return wrap(native("next",dataId(this),1));}
        get data() {return native("text",dataId(this));}
        set data(value) {edit("setText",dataId(this),value===null?"":string(value));}
    }
    class Text extends CharacterData {}
    class Comment extends CharacterData {}
    class DocumentType extends Node {
        remove() {detach(state(this,DocumentType).id);}
    }
    function insertItems(op,parent,items,relative=false) {
        // Convert every DOMString before moving any node. Page-defined
        // iterators must never supply arguments to the private binding.
        const args=create(null);
        args[0]=op;
        args[1]=relative?nodeId(parent):parentId(parent);
        args[2]=items.length;
        args.length=items.length+3;
        for(let i=0; i<items.length; i++) {
            const s=apply(weakGet,states,[items[i]]);
            args[i+3]=isNode(s) ? childId(items[i]) : string(items[i]);
        }
        if(relative) {
            const id=args[1], owner=native("parent",id);
            if(owner===null)return;
            if(!items.length){
                if(op==="replaceWith")edit("remove",owner,id);
                return;
            }
            // A multi-item fragment moves its inputs before insertion.
            // Find the first surviving reference outside that set.
            const moving=create(null);
            for(let i=3;i<args.length;i++)if(typeof args[i]==="number")moving[args[i]]=true;
            args[1]=owner;
            const movesParent=items.length>1&&moving[owner]&&native("kind",owner)===11;
            if(op==="replaceWith" && !movesParent && (!moving[id] || items.length===1)){
                args[0]="replaceChild";
                args[args.length++]=id;
            } else {
                let ref=op==="before"?id:native("next",id,0);
                if(movesParent&&op==="before"){
                    let previous=native("previous",id,0);
                    while(previous!==null&&moving[previous])previous=native("previous",previous,0);
                    // The parent's children move before we inspect its first child.
                    if(previous===null)ref=null;
                }
                while(ref!==null&&moving[ref])ref=native("next",ref,0);
                args[0]=ref===null?"append":"textBefore";
                if(ref!==null)args[args.length++]=ref;
            }
        }
        apply(edit,undefined,args);
    }
    class ParentNode extends Node {
        get children(){return childList(this,"children");}
        get firstElementChild() {return wrap(native("firstChild",parentId(this),1));}
        get lastElementChild() {return wrap(native("lastChild",parentId(this),1));}
        get childElementCount() {
            let n=0;
            for(let child=native("firstChild",parentId(this),1);child!==null;child=native("next",child,1)) n++;
            return n;
        }
        append(...items) {insertItems("append",this,items);}
        prepend(...items) {insertItems("prepend",this,items);}
        replaceChildren(...items) {insertItems("replace",this,items);}
    }
    class DocumentFragment extends ParentNode {
        querySelector(selector) {return select("first",state(this,DocumentFragment).id,arguments);}
        querySelectorAll(selector) {return select("all",state(this,DocumentFragment).id,arguments);}
    }
    function shadowOwner(object) {
        const host=apply(weakGet,shadowHosts,[object]);
        if(!host) throw new BadReceiver("Expected a shadow root");
        return host;
    }
    class ShadowRoot extends DocumentFragment {
        get host(){return shadowOwner(this);}
        get mode(){shadowOwner(this);return "open";}
        get innerHTML(){shadowOwner(this);return native("html",nodeId(this),0);}
        set innerHTML(v){
            shadowOwner(this);
            edit("setHTML",nodeId(this),"innerHTML",v===null?"":string(v));
        }
    }
    const hostTags={__proto__:null,article:1,aside:1,blockquote:1,body:1,div:1,footer:1,
        h1:1,h2:1,h3:1,h4:1,h5:1,h6:1,header:1,main:1,nav:1,p:1,section:1,span:1};
    function elementId(object,count,required) {
        const id=receiver(object);
        if(count<required) throw new BadReceiver("Missing element argument");
        return id;
    }
    const nullArray=Object.setPrototypeOf, proto=Array.prototype;
    function attributeNames(id,data) {
        const names=nullArray([],null);
        for(let i=0;;i++) {
            const name=native("attributeAt",id,i);
            if(name===null) break;
            if(name==="") continue;
            const key=data ? dataKey(name) : name;
            if(key!==null) names[names.length]=key;
        }
        return names;
    }

    const attributeMaps=new WeakTable(), mapStates=new WeakTable(), attrStates=new WeakTable();
    function attributeState(map) {
        const s=apply(weakGet,mapStates,[map]);
        if(!s)throw new BadReceiver("Expected attributes");
        const epoch=native("treeEpoch"), edits=native("edits");
        if(s.epoch===epoch&&s.edits===edits)return s;
        const byName=create(null), ordered=nullArray([],null);
        let longest=0;
        for(let i=0;;i++){
            const name=native("attributeAt",s.id,i);
            if(name===null)break;
            if(!name)continue;
            if(name.length>longest)longest=name.length;
            const entry=s.byName[name]??{__proto__:null,name,map,attr:null,slot:i};
            entry.slot=i;
            byName[name]=entry;
            ordered[ordered.length]=entry;
        }
        s.byName=byName;
        s.longest=longest;
        s.ordered=ordered;
        s.epoch=epoch;
        s.edits=edits;
        return s;
    }
    function attributeEntry(attr) {
        const e=apply(weakGet,attrStates,[attr]);
        if(!e)throw new BadReceiver("Expected an attribute");
        return e;
    }
    function attributeOwner(e) {
        const s=attributeState(e.map);
        return s.byName[e.name]===e?s.owner:null;
    }
    function attrValue(attr) {
        const e=attributeEntry(attr), owner=attributeOwner(e);
        return owner===null?"":native("valueAt",receiver(owner),e.slot);
    }
    function setAttrValue(attr,v){
        const e=attributeEntry(attr), text=string(v), owner=attributeOwner(e);
        if(owner!==null)edit("setAttribute",receiver(owner),e.name,text);
    }
    class Attr {
        constructor(){throw new BadReceiver("Illegal constructor");}
        get name(){return attributeEntry(this).name;}
        get localName(){return attributeEntry(this).name;}
        get nodeName(){return attributeEntry(this).name;}
        get nodeType(){attributeEntry(this);return 2;}
        get ownerElement(){return attributeOwner(attributeEntry(this));}
        get value(){return attrValue(this);}
        set value(v){setAttrValue(this,v);}
        get nodeValue(){return attrValue(this);}
        set nodeValue(v){setAttrValue(this,v??"");}
        get textContent(){return attrValue(this);}
        set textContent(v){setAttrValue(this,v??"");}
    }
    function wrapAttr(e) {
        if(!e)return null;
        if(!e.attr) {
            e.attr=create(Attr.prototype);
            apply(weakSet,attrStates,[e.attr,e]);
        }
        return e.attr;
    }
    class NamedNodeMap {
        constructor(){throw new BadReceiver("Illegal constructor");}
        get length(){return attributeState(this).ordered.length;}
        item(i){
            if(!arguments.length)throw new BadReceiver("Expected an index");
            i=i>>>0;
            return wrapAttr(attributeState(this).ordered[i]);
        }
        getNamedItem(name){
            if(!arguments.length)throw new BadReceiver("Expected a name");
            name=string(name);
            const s=attributeState(this);
            return wrapAttr(s.byName[s.html?foldAscii(name):name]);
        }
        [Symbol.iterator](){return apply(tagIterator,this,[]);}
    }
    function attributesOf(owner){
        const id=receiver(owner);
        let map=apply(weakGet,attributeMaps,[owner]);
        if(map)return map;
        function read(k) {
            if(typeof k!=="string")return undefined;
            const s=attributeState(map);
            return wrapAttr(listIndex(k)?s.ordered[k]:s.byName[k])??undefined;
        }
        map=new ProxyType(create(NamedNodeMap.prototype),{
            __proto__:null,
            get(t,k,r){return k in t?readProp(t,k,r):read(k);},
            has(t,k){return k in t||read(k)!==undefined;},
            defineProperty(t,k,d){return !listIndex(k)&&defineProp(t,k,d);}
        });
        const html=native("namespaceURI",id)===htmlURI;
        apply(weakSet,mapStates,[map,{__proto__:null,id,owner,html,epoch:null,edits:null,byName:create(null),ordered:null}]);
        apply(weakSet,attributeMaps,[owner,map]);
        return map;
    }
    // HTML §3.2.6.6. Map ASCII capitals only. Avoid page conversions
    // or inherited setters while enumerating the live attribute list.
    const codeAt=String.prototype.charCodeAt, characterOf=String.fromCharCode;
    function dataKey(name) {
        if(apply(slice,name,[0,5])!=="data-") return null;
        let key="";
        for(let i=5;i<name.length;i++) {
            const c=apply(codeAt,name,[i]);
            if(c>=65 && c<=90) return null;
            if(c===45) {
                const next=apply(codeAt,name,[i+1]);
                if(next>=97 && next<=122) {
                    key+=characterOf(next-32);
                    i++;
                    continue;
                }
            }
            key+=name[i];
        }
        return key;
    }
    function dataName(key) {
        let name="data-";
        for(let i=0;i<key.length;i++) {
            const c=apply(codeAt,key,[i]);
            if(c===45) {
                const next=apply(codeAt,key,[i+1]);
                if(next>=97 && next<=122) return null;
            }
            name+=c>=65 && c<=90 ? "-"+characterOf(c+32) : key[i];
        }
        return name;
    }
    const datasets=new WeakMap(), ProxyType=Proxy;
    const readOwn=Reflect.getOwnPropertyDescriptor, propertyKeys=Reflect.ownKeys;
    const readProp=Reflect.get, writeProp=Reflect.set, dropProp=Reflect.deleteProperty;
    const hasProp=Reflect.has, defineProp=Reflect.defineProperty;
    class DOMStringMap {
        constructor() {throw new BadReceiver("Illegal constructor");}
    }
    define(DOMStringMap.prototype,Symbol.toStringTag,{value:"DOMStringMap",configurable:true});
    define(window,"DOMStringMap",{value:DOMStringMap,writable:true,configurable:true});
    function dataset(owner) {
        const id=receiver(owner), known=apply(weakGet,datasets,[owner]);
        if(known) return known;
        function read(key) {
            if(typeof key!=="string") return null;
            const name=dataName(key);
            return name===null ? null : native("getAttribute",receiver(owner),name);
        }
        function set(key,value) {
            value=string(value);
            const name=dataName(key);
            if(name===null) throw new Failure("Invalid dataset key","SyntaxError");
            edit("setAttribute",id,name,value);
            return true;
        }
        const result=new ProxyType(create(DOMStringMap.prototype),{
            __proto__:null,
            get(t,k,r) {return read(k) ?? readProp(t,k,r);},
            has(t,k) {return read(k)!==null || hasProp(t,k);},
            set(t,k,v,r) {
                if(r!==result || typeof k!=="string") return writeProp(t,k,v,r);
                return set(k,v);
            },
            deleteProperty(t,k) {
                if(typeof k!=="string") return dropProp(t,k);
                const name=dataName(k);
                if(name!==null) edit("removeAttribute",id,name);
                return true;
            },
            defineProperty(t,k,d) {
                if(typeof k!=="string") return defineProp(t,k,d);
                const value=readOwn(d,"value"), configurable=readOwn(d,"configurable");
                if((!value && !readOwn(d,"writable")) || (configurable && !configurable.value)) return false;
                return set(k,value ? value.value : undefined);
            },
            getOwnPropertyDescriptor(t,k) {
                const value=read(k);
                return value===null ? readOwn(t,k)
                    : {__proto__:null,value,enumerable:true,writable:true,configurable:true};
            },
            ownKeys(t) {
                const keys=attributeNames(id,true), symbols=propertyKeys(t);
                for(let i=0;i<symbols.length;i++) keys[keys.length]=symbols[i];
                return keys;
            },
            preventExtensions() {return false;}
        });
        apply(weakSet,datasets,[owner,result]);
        return result;
    }
    // DOM §4.3. Observe the native record suffix of each completed edit.
    // Registration buckets are weakly keyed by wrapper. The observer
    // keeps only weak references for disconnect.
    const observerStates=new WeakMap(), registrations=new WeakMap();
    const MapType=Map, WeakType=WeakMap, Ref=WeakRef, deref=WeakRef.prototype.deref;
    const each=Map.prototype.forEach, arrayProto=Array.prototype;
    const sortObservers=Array.prototype.sort;
    let sequence=0, watching=0, scheduled=false, pending=new MapType(), transient=new WeakType();
    function bucket(map,node) {
        let table=apply(weakGet,map,[node]);
        if(!table) apply(weakSet,map,[node,table=new MapType()]);
        return table;
    }
    function observer(object) {
        const s=apply(weakGet,observerStates,[object]);
        if(!s) throw new BadReceiver("Expected a MutationObserver");
        return s;
    }
    function records(s) {
        const list=s.records;
        s.records=nullArray([],null);
        return nullArray(list,arrayProto);
    }
    // A transient registration alone has no delivery slot in the FIFO.
    let expiring=false;
    function expire() {
        expiring=false;
        if(!scheduled) transient=new WeakType();
    }
    function notify() {
        scheduled=false;
        transient=new WeakType();
        const batch=nullArray([],null);
        apply(each,pending,[s=>{batch[batch.length]=s;}]);
        pending=new MapType();
        apply(sortObservers,batch,[(a,b)=>a.index-b.index]);
        for(let i=0;i<batch.length;i++) {
            const s=batch[i];
            if(!s.records.length) continue;
            const list=records(s);
            try {apply(s.callback,s.object,[list,s.object]);}
            catch(e) {native("error");}
        }
    }
    class MutationRecord {
        constructor(){throw new BadReceiver("Illegal constructor");}
    }
    class MutationObserver {
        constructor(callback) {
            if(typeof callback!=="function") throw new BadReceiver("Expected a callback");
            apply(weakSet,observerStates,[this,{
                object:this, callback, index:sequence++, records:nullArray([],null),
                refs:nullArray([],null), trim:64
            }]);
        }
        observe(target,options=undefined) {
            const s=observer(this), id=nodeId(target);
            const o=options ?? create(null);
            if(typeof o!=="object" && typeof o!=="function")
                throw new BadReceiver("Expected observer options");
            const names=o.attributeFilter;
            let filter=null;
            if(names!==undefined) {
                if(names===null || (typeof names!=="object" && typeof names!=="function"))
                    throw new BadReceiver("Expected an attribute filter");
                filter=create(null);
                for(const name of names) filter[string(name)]=true;
            }
            const attrOld=o.attributeOldValue, attrs=o.attributes, chars=o.characterData,
                charOld=o.characterDataOldValue, children=!!o.childList, subtree=!!o.subtree;
            const attributes=attrs===undefined ? (filter!==null || attrOld!==undefined) : !!attrs;
            const characterData=chars===undefined ? charOld!==undefined : !!chars;
            if(!(attributes || characterData || children) || (!attributes && (filter || attrOld))
                || (!characterData && charOld)) throw new BadReceiver("Invalid observer options");
            native("observed",id);
            const table=bucket(registrations,target), prior=apply(get,table,[s]);
            if(prior) prior.active=false;
            else {
                if(s.refs.length>=s.trim) {
                    let n=0;
                    for(let i=0;i<s.refs.length;i++)
                        if(apply(deref,s.refs[i],[])) s.refs[n++]=s.refs[i];
                    watching-=s.refs.length-n;
                    s.refs.length=n;
                    s.trim=n*2+64;
                }
                s.refs[s.refs.length]=new Ref(target);
                watching++;
            }
            apply(put,table,[s,{active:true,s,attributes,characterData,children,subtree,
                attrOld:!!attrOld,charOld:!!charOld,filter}]);
        }
        takeRecords() {return records(observer(this));}
        disconnect() {
            const s=observer(this);
            for(let i=0;i<s.refs.length;i++) {
                const node=apply(deref,s.refs[i],[]);
                if(!node) continue;
                const table=apply(weakGet,registrations,[node]);
                apply(get,table,[s]).active=false;
                apply(erase,table,[s]);
            }
            watching-=s.refs.length;
            s.refs.length=0;
            s.records.length=0;
        }
    }
    function recordNodes(index,key) {
        const list=create(NodeList.prototype);
        let length=0;
        while(key!==null) {
            const id=native("record",index,key,length);
            if(id===null) break;
            constant(list,length++,wrap(id));
        }
        apply(weakSet,listLengths,[list,length]);
        return list;
    }
    function visitRegistrations(id,path,visit) {
        for(let i=0;i<path.length/2;i++) {
            const at=tagId(path,i);
            const node=apply(get,wrappers,[at]);
            if(!node) continue;
            function check(r) {
                if(r.active && (at===id || r.subtree)) visit(r);
            }
            const entries=apply(weakGet,registrations,[node]), moved=apply(weakGet,transient,[node]);
            if(entries) apply(each,entries,[check]);
            if(moved) apply(each,moved,[check]);
        }
    }
    function queueRecord(i,id=native("record",i,"target"),attribute=undefined) {
        if(id===null) return;
        const path=native("ancestors",id);
        if(!path.length)return;
        const type=attribute===undefined?native("record",i,"type"):"attributes";
        const name=type==="attributes"?(attribute??native("record",i,"name")):null;
        const interested=new MapType();
        let removed=null, matched=false;
        visitRegistrations(id,path,r=>{
            if(r.subtree && type==="childList") {
                if(!removed) {
                    removed=recordNodes(i,"removed");
                    for(let j=0;j<lengthOf(removed);j++)native("observed",nodeId(removed[j]));
                }
                for(let j=0;j<lengthOf(removed);j++)
                    apply(put,bucket(transient,removed[j]),[r,r]);
            }
            if(type==="childList" ? !r.children : type==="characterData" ? !r.characterData :
                !r.attributes || (r.filter && !r.filter[name])) return;
            matched=true;
            const old=type==="attributes" ? r.attrOld : type==="characterData" && r.charOld;
            if(!apply(get,interested,[r.s])) apply(put,interested,[r.s,old]);
        });
        if(!matched) {
            if(!scheduled && !expiring && removed && lengthOf(removed)) {
                expiring=true;
                apply(then,tick,[expire]);
            }
            return;
        }
        apply(each,interested,[(old,s)=>{
            const record=create(MutationRecord.prototype);
            constant(record,"type",type);
            constant(record,"target",wrap(id));
            constant(record,"attributeName",name);
            constant(record,"attributeNamespace",null);
            constant(record,"oldValue",old ? native("record",i,"old") : null);
            const children=type==="childList";
            constant(record,"addedNodes",recordNodes(i,children?"added":null));
            constant(record,"removedNodes",recordNodes(i,children?"removed":null));
            constant(record,"previousSibling",children?wrap(native("record",i,"previous")):null);
            constant(record,"nextSibling",children?wrap(native("record",i,"next")):null);
            s.records[s.records.length]=record;
            apply(put,pending,[s,s]);
        }]);
        if(!scheduled) {
            scheduled=true;
            apply(then,tick,[notify]);
        }
    }
    // Only createElement makes a fresh script. Neither moving a parser
    // script nor inserting fragment markup starts another load.
    const createdScripts=new WeakTable();
    let hasScripts=false;
    function addedScript(id,node) {
        const script=node && apply(weakGet,createdScripts,[node]);
        if(!script || !script.fresh) return;
        const started=native("addedScript",id);
        if(!started) return;
        script.fresh=false;
        if(started===true) return;
        const handler=()=>dispatch(node,new Event("error",{__proto__:null}),true);
        repair(heap.length,{handler,args:[],id:0,level:0,repeat:false,
            due:native("timerNow"),order:++order,index:-1});
    }
    function nodeResult(value) {
        if(typeof value==="string")throw new Failure(value,value);
        return value;
    }
    function mutate(args) {
        const result=apply(native,undefined,args);
        if(args[0]!=="style")nodeResult(result);
        if(args[0]==="removeAttribute" || (args[0]==="toggleAttribute"&&!result)){
            // A later write can reuse the same name before the next read.
            const owner=apply(get,wrappers,[args[1]]);
            const map=owner&&apply(weakGet,attributeMaps,[owner]);
            if(map) {
                const s=apply(weakGet,mapStates,[map]), name=args[2];
                if(name.length<=s.longest)delete s.byName[s.html?foldAscii(name):name];
            }
        }
        return result;
    }
    function edit(...args) {
        if(args[0]==="setHTML" && nodeDocument(args[1])!==document)args[0]="parseHTML";
        if(!watching && !defined && !hasScripts && !hasInert) return mutate(args);
        // A sole text child becomes observable through removedNodes.
        if(args[0]==="setText") {
            let observable=false, replace=false;
            visitRegistrations(args[1],native("ancestors",args[1]),r=>{
                if(r.children || r.subtree) replace=true;
                if(r.characterData) observable=true;
            });
            if(replace) native("firstChild",args[1],0);
            else if(!observable && !hasInert && (!defined || native("firstChild",args[1],1)===null))
                return mutate(args);
        }
        const start=native("recordCount");
        try {return mutate(args);}
        finally {
            const end=native("recordEnd",start,args[1]);
            if(typeof end==="string") {
                if(watching) queueRecord(start,args[1],end);
                if(defined || hasScripts) {
                    const item=attributeReaction(start,args[1],end);
                    if(item) flushCustom(nullArray([item],null));
                }
            } else {
                if(hasInert) maintainOwners(start,end);
                if(watching) for(let i=start;i<end;i++) queueRecord(i);
                if(defined || hasScripts) elementRecords(start,end,args[0]==="setHTML");
            }
        }
    }
    const lower = String.prototype.toLowerCase;
    const styles=new WeakMap(), styleOwners=new WeakMap(), resolved=new WeakMap();
    function styleRead(object) {return apply(weakGet,resolved,[object])?"computed":"style";}
    function mutableStyle(object,supplied=0,required=0) {
        const id=styleId(object,supplied,required);
        if(apply(weakGet,resolved,[object])) throw new Failure("Read-only style","NoModificationAllowedError");
        return id;
    }
    function styleId(object, supplied=0, required=0) {
        const id=receiver(apply(weakGet,styleOwners,[object]));
        if(supplied<required) throw new BadReceiver("Missing argument");
        return id;
    }
    function cssString(value) {return value===null ? "" : string(value);}
    function setStyle(id,key,value,priority) {
        value=cssString(value);
        priority=priority===undefined ? "" : cssString(priority);
        if(value && priority && (priority.length!==9 || apply(lower,priority,[])!=="important")) return;
        edit("style",id,"set",key,value,priority ? 1 : 0);
    }
    class CSSStyleDeclaration {
        constructor() {throw new BadReceiver("Illegal constructor");}
        get parentRule() {styleId(this);return null;}
        get length() {return native(styleRead(this),styleId(this),"length");}
        get cssText() {return native(styleRead(this),styleId(this),"text");}
        set cssText(value) {edit("style",mutableStyle(this),"replace",cssString(value));}
        item(index) {
            return native(styleRead(this),styleId(this,arguments.length,1),"item",+index>>>0) ?? "";
        }
        getPropertyValue(key) {
            return native(styleRead(this),styleId(this,arguments.length,1),"get",string(key));
        }
        getPropertyPriority(key) {
            return native(styleRead(this),styleId(this,arguments.length,1),"priority",string(key));
        }
        setProperty(key,value,priority=undefined) {
            setStyle(mutableStyle(this,arguments.length,2),string(key),value,priority);
        }
        removeProperty(key) {
            return edit("style",mutableStyle(this,arguments.length,1),"remove",string(key));
        }
    }
    define(CSSStyleDeclaration.prototype,Symbol.toStringTag,{value:"CSSStyleDeclaration",configurable:true});
    define(window,"CSSStyleDeclaration",{value:CSSStyleDeclaration,writable:true,configurable:true});
    function styleIndex(key) {
        if(typeof key!=="string" || key.length>10) return -1;
        const i=(+key)>>>0;
        return i!==4294967295 && stringify(i)===key ? i : -1;
    }
    function style(owner,computed=false) {
        const op=computed?"computed":"style";
        const id=receiver(owner), known=!computed && apply(weakGet,styles,[owner]);
        if(known) return known;
        function key(t,k) {
            return typeof k==="string" && !readOwn(t,k) ? native("styleKey",k) : null;
        }
        const result=new ProxyType(create(CSSStyleDeclaration.prototype),{
            __proto__:null,
            get(t,k,r) {
                const i=styleIndex(k);
                if(i>=0) return native(op,id,"item",i);
                const name=key(t,k);
                if(name!==null) return native(styleRead(r),styleId(r),"get",name);
                return readProp(t,k,r);
            },
            has(t,k) {
                const i=styleIndex(k);
                return i>=0 ? i<native(op,id,"length") : hasProp(t,k) || key(t,k)!==null;
            },
            set(t,k,v,r) {
                if(styleIndex(k)>=0) return false;
                const name=key(t,k);
                if(name===null) return writeProp(t,k,v,r);
                if(computed) throw new Failure("Read-only style","NoModificationAllowedError");
                setStyle(mutableStyle(r),name,v);
                return true;
            },
            defineProperty(t,k,d) {
                return styleIndex(k)<0 && (!computed || key(t,k)===null) && defineProp(t,k,d);
            },
            deleteProperty(t,k) {
                const i=styleIndex(k);
                return i<0 ? dropProp(t,k) : i>=native(op,id,"length");
            },
            getOwnPropertyDescriptor(t,k) {
                const i=styleIndex(k);
                if(i<0) return readOwn(t,k);
                const value=native(op,id,"item",i);
                return value===undefined ? undefined :
                    {__proto__:null,value,enumerable:true,writable:false,configurable:true};
            },
            ownKeys(t) {
                const keys=nullArray([],null), count=native(op,id,"length"), other=propertyKeys(t);
                for(let i=0;i<count;i++) keys[i]=stringify(i);
                for(let i=0;i<other.length;i++) keys[keys.length]=other[i];
                return keys;
            },
            preventExtensions() {return false;}
        });
        if(computed) apply(weakSet,resolved,[result,true]);
        else apply(weakSet,styles,[owner,result]);
        apply(weakSet,styleOwners,[result,owner]);
        return result;
    }
    if(native("hasComputedStyle")) {
        const methods={
            getComputedStyle(element,pseudo=undefined) {
                receiver(element);
                if(pseudo!=null && string(pseudo)!=="") throw new BadReceiver("Unsupported pseudo-element");
                return style(element,true);
            }
        };
        define(window,"getComputedStyle",{value:methods.getComputedStyle,enumerable:true,writable:true,configurable:true});
    }
    function adjacentPosition(key) {
        const where=key.length<=11 ? apply(lower,key,[]) : "";
        if(where!=="beforebegin" && where!=="afterbegin" &&
           where!=="beforeend" && where!=="afterend") throw new Failure("Invalid position","SyntaxError");
        return where;
    }
    function adjacent(id,key,element,text) {
        const where=adjacentPosition(key);
        const inside=where==="afterbegin" || where==="beforeend";
        const parent=inside?id:native("parent",id);
        if(parent===null) return false;
        const before=where==="beforebegin"?id:where==="afterbegin"?native("firstChild",id,0):
                     where==="afterend"?native("next",id,0):null;
        if(element!==null) edit("insert",parent,element,before===null?-1:before);
        else if(before===null) edit("append",parent,1,text);
        else edit("textBefore",parent,1,text,before);
        return true;
    }
    class Element extends ParentNode {
        scrollIntoView(options=undefined) {
            const id=receiver(this);
            let top=true;
            if(options!=null && (typeof options==="object" || typeof options==="function")) {
                scrollBehavior(options);
                const block=options.block;
                if(block!==undefined) {
                    const value=string(block);
                    if(value!=="start" && value!=="center" && value!=="end" && value!=="nearest")
                        throw new BadReceiver("Invalid scroll alignment");
                    top=value!=="end";
                }
            } else if(options!=null)top=!!options;
            native("window","into",id,+top);
        }
        get shadowRoot(){receiver(this);return apply(weakGet,shadowRoots,[this])??null;}
        attachShadow(options) {
            const id=receiver(this), mode=string(options?.mode);
            const name=native("localName",id);
            if(mode!=="open"&&mode!=="closed")throw new BadReceiver("Invalid shadow root mode");
            if(mode!=="open" || native("namespaceURI",id)!==htmlURI ||
               (!hostTags[name] && !validName(name)) || apply(weakGet,shadowRoots,[this]))
                throw new Failure("Unsupported shadow root","NotSupportedError");
            const shadow=wrap(nodeResult(native("newShadow",id)));
            setPrototype(shadow,ShadowRoot.prototype);
            apply(weakSet,shadowHosts,[shadow,this]);
            apply(weakSet,shadowRoots,[this,shadow]);
            return shadow;
        }
        get namespaceURI() {return native("namespaceURI",receiver(this));}
        get style() {return style(this);}
        set style(value) {edit("style",receiver(this),"replace",cssString(value));}
        get innerHTML() {return native("html",receiver(this),0);}
        set innerHTML(v) {edit("setHTML",receiver(this),"innerHTML",v===null?"":string(v));}
        get outerHTML() {return native("html",receiver(this),1);}
        set outerHTML(v) {edit("setHTML",receiver(this),"outerHTML",v===null?"":string(v));}
        insertAdjacentHTML(position,markup) {
            const id=elementId(this,arguments.length,2);
            const key=string(position), text=string(markup);
            edit("setHTML",id,adjacentPosition(key),text);
        }
        insertAdjacentText(position,text) {
            const id=elementId(this,arguments.length,2);
            adjacent(id,string(position),null,string(text));
        }
        insertAdjacentElement(position,element) {
            const id=elementId(this,arguments.length,2);
            return adjacent(id,string(position),receiver(element),null)?element:null;
        }
        get attributes(){return attributesOf(this);}
        get dataset() {return dataset(this);}
        getAttributeNames() {return nullArray(attributeNames(receiver(this),false),proto);}
        getAttribute(name) {
            return native("getAttribute",elementId(this,arguments.length,1),string(name));
        }
        hasAttribute(name) {
            return native("getAttribute",elementId(this,arguments.length,1),string(name))!==null;
        }
        setAttribute(name,value) {
            edit("setAttribute",elementId(this,arguments.length,2),string(name),string(value));
        }
        removeAttribute(name) {
            edit("removeAttribute",elementId(this,arguments.length,1),string(name));
        }
        toggleAttribute(name,force=undefined) {
            return edit("toggleAttribute",elementId(this,arguments.length,1),
                string(name),force===undefined ? -1 : force ? 1 : 0);
        }
        constructor() {throw new BadReceiver("Illegal constructor");}
        remove() {detach(receiver(this));}
        matches(selector) {return select("matches",receiver(this),arguments);}
        closest(selector) {return select("closest",receiver(this),arguments);}
        querySelector(selector) {return select("first",receiver(this),arguments);}
        querySelectorAll(selector) {return select("all",receiver(this),arguments);}
        get previousElementSibling() {return wrap(native("previous",receiver(this),1));}
        get nextElementSibling() {return wrap(native("next",receiver(this),1));}
        get localName() {return native("localName",receiver(this));}
        getElementsByClassName(name){receiver(this);return tags(this,arguments,"class");}
        getElementsByTagName(name) {receiver(this);return tags(this,arguments);}
        get tagName() {return native("name",receiver(this));}
        get id() {return native("getAttribute",receiver(this),"id") ?? "";}
        set id(value) {edit("setAttribute",receiver(this),"id",string(value));}
        get className() {return native("getAttribute",receiver(this),"class") ?? "";}
        set className(value) {edit("setAttribute",receiver(this),"class",string(value));}
        get classList() {
            const s=state(this,Element);
            if(!s.tokens) {
                s.tokens=create(TokenList.prototype);
                register(s.tokens,s.id,TokenList,false,this);
            }
            return s.tokens;
        }
    }
    for(const type of [Element,CharacterData,DocumentType]) {
        for(const name of ["before","after","replaceWith"]) {
            define(type.prototype,name,{__proto__:null,enumerable:true,writable:true,configurable:true,
                value(...items){
                    if(type===Element)receiver(this);
                    else if(type===CharacterData)dataId(this);
                    else state(this,DocumentType);
                    insertItems(name,this,items,true);
                }
            });
        }
    }
    for(const [key,name] of [
        ["role","role"],["ariaLabel","aria-label"],["ariaLive","aria-live"],
        ["ariaExpanded","aria-expanded"],["ariaPressed","aria-pressed"],
        ["ariaHidden","aria-hidden"],["ariaSelected","aria-selected"],
        ["ariaDisabled","aria-disabled"],["ariaChecked","aria-checked"],
        ["ariaCurrent","aria-current"],["ariaBusy","aria-busy"]
    ]) define(Element.prototype,key,{
        enumerable:true,configurable:true,
        get(){return native("getAttribute",receiver(this),name);},
        set(value){
            const id=receiver(this);
            if(value==null) edit("removeAttribute",id,name);
            else edit("setAttribute",id,name,string(value));
        }
    });
    const boxes=new WeakTable();
    let svgMeasure;
    let observe, geometryCount=0, mediaCount=0, resizeCount=0;
    function watch(count) {
        geometryCount=count;
        native("observeGeometry",geometryCount+mediaCount+resizeCount);
    }
    if(native("hasGeometry")) {
        const round=Math.round, min=Math.min, max=Math.max;
        function box(target,mutable=false) {
            const b=apply(weakGet,boxes,[target]);
            if(!b || (mutable && !b.mutable)) throw new BadReceiver("Illegal invocation");
            return b;
        }
        function initRect(self,mutable,x,y,width,height) {
            apply(weakSet,boxes,[self,{mutable,x:+x,y:+y,width:+width,height:+height}]);
        }
        function fromRect(type,r) {
            if(r==null) return new type();
            if(typeof r!=="object" && typeof r!=="function") throw new BadReceiver("Expected a rect");
            return new type(r.x,r.y,r.width,r.height);
        }
        class DOMRectReadOnly {
            constructor(x=0,y=0,width=0,height=0) {
                initRect(this,false,x,y,width,height);
            }
            static fromRect(r=undefined) {return fromRect(DOMRectReadOnly,r);}
            get top() {const b=box(this);return min(b.y,b.y+b.height);}
            get bottom() {const b=box(this);return max(b.y,b.y+b.height);}
            get left() {const b=box(this);return min(b.x,b.x+b.width);}
            get right() {const b=box(this);return max(b.x,b.x+b.width);}
            toJSON() {
                const {x,y,width,height}=box(this);
                return {x,y,width,height,top:min(y,y+height),bottom:max(y,y+height),
                    left:min(x,x+width),right:max(x,x+width)};
            }
        }
        class DOMRect {
            constructor(x=0,y=0,width=0,height=0) {initRect(this,true,x,y,width,height);}
            static fromRect(r=undefined) {return fromRect(DOMRect,r);}
        }
        setPrototype(DOMRect.prototype,DOMRectReadOnly.prototype);
        setPrototype(DOMRect,DOMRectReadOnly);
        for(const key of ["top","bottom","left","right","toJSON"]) {
            define(DOMRectReadOnly.prototype,key,{enumerable:true});
        }
        for(const key of ["x","y","width","height"]) {
            const get=function(){return box(this)[key];};
            define(DOMRectReadOnly.prototype,key,{enumerable:true,configurable:true,get});
            define(DOMRect.prototype,key,{enumerable:true,configurable:true,
                get(){return box(this,true)[key];},
                set(value){box(this,true)[key]=+value;}});
        }
        define(window,"DOMRectReadOnly",{value:DOMRectReadOnly,writable:true,configurable:true});
        define(window,"DOMRect",{value:DOMRect,writable:true,configurable:true});
        observe=installGeometry(native,receiver,DOMRectReadOnly,constant,watch);

        // Read all primitive fields before any page code can run.
        const field=i=>native("geometryField",i);
        svgMeasure={
            getBBox(){
                const x=native("svgBox",receiver(this),0);
                return new DOMRect(x,field(1),field(2),field(3));
            },
            getComputedTextLength(){return native("svgBox",receiver(this),1);}
        };
        const methods={
            getBoundingClientRect(){
                const x=native("geometry",receiver(this));
                return new DOMRect(x,field(1),field(2),field(3));
            }
        };
        const elementScrolling={
            scrollTo(){scrollArgs(arguments,"boxTo",receiver(this));},
            scrollBy(){scrollArgs(arguments,"boxBy",receiver(this));}
        };
        for(const name of ["scroll","scrollTo","scrollBy"]) {
            define(Element.prototype,name,{enumerable:true,configurable:true,writable:true,
                value:name==="scrollBy"?elementScrolling.scrollBy:elementScrolling.scrollTo});
        }
        for(const [name,index,mask] of [["scrollLeft",19,1],["scrollTop",20,2]]) {
            define(Element.prototype,name,{configurable:true,enumerable:true,
                get(){
                    native("geometry",receiver(this));
                    return field(index);
                },
                set(value){
                    const id=receiver(this), px=+value;
                    native("window","boxTo",px,px,mask,id);
                }
            });
        }
        define(Element.prototype,"getBoundingClientRect",{enumerable:true,configurable:true,
            writable:true,value:methods.getBoundingClientRect});
        for(const [name,index] of [["offsetWidth",2],["offsetHeight",3],["clientWidth",4],["clientHeight",5],
            ["scrollWidth",17],["scrollHeight",18]]) {
            define(Element.prototype,name,{configurable:true,enumerable:true,get(){
                native("geometry",receiver(this));
                return round(field(index))+0;
            }});
        }
    }
    class SVGElement extends Element {
        get ownerSVGElement() {
            let id=receiver(this);
            if(native("namespaceURI",id)!==svgURI) throw new BadReceiver("Expected SVG");
            while((id=native("parentElement",id))!==null) {
                if(native("namespaceURI",id)!==svgURI) break;
                if(native("localName",id)==="svg") return wrap(id);
            }
            return null;
        }
    }
    class SVGSVGElement extends SVGElement {}
    class SVGGraphicsElement extends SVGElement {}
    class SVGGeometryElement extends SVGGraphicsElement {}
    class SVGTextContentElement extends SVGGraphicsElement {}
    class SVGTextElement extends SVGTextContentElement {}
    class SVGRectElement extends SVGGeometryElement {}
    class SVGCircleElement extends SVGGeometryElement {}
    class SVGEllipseElement extends SVGGeometryElement {}
    class SVGLineElement extends SVGGeometryElement {}
    const svgTypes={__proto__:null,svg:SVGSVGElement,text:SVGTextElement,rect:SVGRectElement,
        circle:SVGCircleElement,ellipse:SVGEllipseElement,line:SVGLineElement};
    if(svgMeasure) {
        define(SVGGraphicsElement.prototype,"getBBox",
            {value:svgMeasure.getBBox,writable:true,enumerable:true,configurable:true});
        define(SVGTextContentElement.prototype,"getComputedTextLength",
            {value:svgMeasure.getComputedTextLength,writable:true,enumerable:true,configurable:true});
    }
    for(const type of [SVGElement,SVGSVGElement,SVGGraphicsElement,SVGGeometryElement,
        SVGTextContentElement,SVGTextElement,SVGRectElement,SVGCircleElement,SVGEllipseElement,SVGLineElement]){
        define(type.prototype,Symbol.toStringTag,{value:type.name,configurable:true});
        define(window,type.name,{value:type,configurable:true,writable:true});
    }
    // Autonomous HTML elements share the ordinary node wrapper. Snapshot
    // reaction targets before running constructors or lifecycle callbacks.
    const registry=new Table(), byConstructor=new Table(), waiting=new Table();
    const instances=new WeakTable(), ResultPromise=Promise, construct=Reflect.construct;
    const reserved={__proto__:null,"annotation-xml":1,"color-profile":1,
        "font-face":1,"font-face-src":1,"font-face-uri":1,"font-face-format":1,
        "font-face-name":1,"missing-glyph":1};
    let defining=false, defined=false, building=null;
    function validName(name) {
        let dash=false;
        for(let i=0;i<name.length;i++) {
            const c=name[i];
            if(c>="a" && c<="z") continue;
            if(!i) return false;
            if(c==="-") dash=true;
            else if(c!=="." && c!=="_" && !(c>="0" && c<="9")) return false;
        }
        return dash && !reserved[name];
    }
    function lifecycle(node,fn,args) {
        if(fn) try {apply(fn,node,args);} catch(e) {native("error");}
    }
    const attached=new WeakTable(), reactions=new WeakTable();
    function upgradeOne(node,def,fresh=false) {
        if(apply(weakGet,instances,[node])) return;
        const id=receiver(node), previous=building, frame={__proto__:null,def,node,used:false};
        const names=attributeNames(id,false), initial=nullArray([],null);
        for(let i=0;i<names.length;i++) {
            const name=names[i];
            if(def.observed[name]) initial[initial.length]=[name,null,native("getAttribute",id,name),null];
        }
        const initiallyConnected=connectedNode(id);
        apply(weakSet,instances,[node,frame]);
        building=frame;
        try {
            if(construct(def.ctor,[])!==node || !frame.used)
                throw new BadReceiver("Expected an HTMLElement");
            if(fresh && (native("parent",id)!==null || native("firstChild",id,0)!==null ||
                         native("attributeAt",id,0)!==null))
                throw new BadReceiver("Modified element in constructor");
        } catch(e) {
            native("error");
            if(fresh) {
                const failed=wrap(nodeResult(native("element",root,def.name)));
                apply(weakSet,instances,[failed,create(null)]);
                return failed;
            }
            return;
        } finally {building=previous;}
        apply(weakSet,instances,[node,def]);
        const connected=connectedNode(id);
        apply(weakSet,attached,[node,connected]);
        const callbacks=nullArray([],null);
        for(let i=0;i<initial.length;i++)
            callbacks[callbacks.length]={__proto__:null,node,fn:def.attribute,args:initial[i]};
        if(initiallyConnected) callbacks[callbacks.length]={__proto__:null,node,fn:def.connected,args:[]};
        flushCustom(callbacks);
        return node;
    }
    function candidates(id,kind,list,only) {
        const slots=native("candidates",id);
        if(!slots.length)return;
        const stack=nullArray([{__proto__:null,slots,index:0}],null);
        while(stack.length) {
            const frame=stack[stack.length-1];
            const at=tagId(frame.slots,frame.index++);
            if(at===null) {stack.length--;continue;}
            const name=native("localName",at);
            if(hasScripts && kind==="added" && name==="script")
                addedScript(at,apply(get,wrappers,[at]));
            const def=apply(get,registry,[name]);
            if(def && (!only || def===only)) {
                const node=wrap(at), instance=apply(weakGet,instances,[node]);
                if(!instance && kind!=="removed") list[list.length]={__proto__:null,node,def};
                else if(instance===def && kind!=="upgrade") {
                    const active=kind==="added";
                    if(active!==!!apply(weakGet,attached,[node])) {
                        apply(weakSet,attached,[node,active]);
                        const fn=active?def.connected:def.disconnected;
                        if(fn) list[list.length]={__proto__:null,node,fn,args:[]};
                    }
                }
            }
            const wrapper=apply(get,wrappers,[at]);
            const shadow=wrapper && apply(weakGet,shadowRoots,[wrapper]);
            if(shadow)stack[stack.length]={__proto__:null,slots:native("candidates",nodeId(shadow)),index:0};
        }
    }
    function flushCustom(list) {
        // A nested edit must first drain older reactions for that element.
        for(let i=0;i<list.length;i++) {
            const r=list[i];
            let q=apply(weakGet,reactions,[r.node]);
            if(!q) {
                q={__proto__:null,all:nullArray([],null),at:0};
                apply(weakSet,reactions,[r.node,q]);
            }
            q.all[q.all.length]=r;
        }
        for(let i=0;i<list.length;i++) {
            const node=list[i].node, q=apply(weakGet,reactions,[node]);
            if(!q) continue;
            while(q.at<q.all.length) {
                const r=q.all[q.at++];
                if(r.def) upgradeOne(node,r.def);
                else lifecycle(node,r.fn,r.args);
            }
            apply(weakSet,reactions,[node,null]);
        }
    }
    function upgradeTree(id,only) {
        const list=nullArray([],null);
        candidates(id,"upgrade",list,only);
        flushCustom(list);
    }
    function attributeReaction(i,id,name=undefined) {
        const node=apply(get,wrappers,[id]);
        if(!node) return;
        const def=apply(weakGet,instances,[node]);
        if(name===undefined) name=native("record",i,"name");
        if(hasScripts && name==="async") {
            const script=apply(weakGet,createdScripts,[node]);
            if(script) script.forceAsync=false;
        }
        if(hasScripts && name==="src" && connectedNode(id)) addedScript(id,node);
        if(def && def.observed && def.observed[name])
            return {__proto__:null,node,fn:def.attribute,
                args:[name,native("record",i,"old"),native("getAttribute",id,name),null]};
    }
    function elementRecords(start,end,parsed) {
        const list=nullArray([],null);
        for(let i=start;i<end;i++) {
            const type=native("record",i,"type");
            if(type==="characterData") continue;
            const id=native("record",i,"target");
            if(id===null) continue;
            if(type==="attributes") {
                const item=attributeReaction(i,id);
                if(item) list[list.length]=item;
            } else if(type==="childList") {
                const connected=connectedNode(id);
                for(let pass=defined?0:1;pass<2;pass++) {
                    const key=pass?"addedElement":"removedElement";
                    for(let j=0;;j++) {
                        const child=native("record",i,key,j);
                        if(child===null) break;
                        if(child===-1) continue;
                        if(!pass || connected) candidates(child,pass?"added":"removed",list);
                        else if(defined && parsed) candidates(child,"upgrade",list);
                    }
                }
            }
        }
        flushCustom(list);
    }
    function htmlId(node) {
        const id=receiver(node);
        if(native("namespaceURI",id)!==htmlURI) throw new BadReceiver("Expected HTML element");
        return id;
    }
    const decimal=parseInt;
    const blocks={__proto__:null,address:1,article:1,aside:1,blockquote:1,div:1,footer:1,
        form:1,h1:1,h2:1,h3:1,h4:1,h5:1,h6:1,header:1,hr:1,li:1,main:1,nav:1,ol:1,
        p:1,pre:1,section:1,table:1,tr:1,ul:1};
    function innerTextOf(rootId){
        if(!connectedNode(rootId))return native("text",rootId);
        const computed=native("hasComputedStyle"), parts=nullArray([],null), ends=create(null);
        const preformatted=create(null), visible=create(null);
        let pending=0,gap=false,pre=0;
        for(let id=rootId;id!==null&&native("kind",id)===1;id=native("parent",id)){
            const name=native("localName",id);
            if(id!==rootId&&name==="pre"&&native("namespaceURI",id)===htmlURI)pre++;
            if(!computed&&(name==="style"||name==="script"||name==="template"||
                native("getAttribute",id,"hidden")!==null))return native("text",rootId);
        }
        function emit(text){
            if(!text)return;
            if(parts.length&&pending)parts[parts.length]=pending===2?"\n\n":"\n";
            else if(gap&&text!=="\n")parts[parts.length]=" ";
            pending=0;gap=false;
            parts[parts.length]=text;
        }
        function line(n){
            if(n>pending)pending=n;
            gap=false;
        }
        function words(text){
            for(let i=0;i<text.length;){
                if(space(text[i])){
                    gap=parts.length>0&&!pending&&parts[parts.length-1]!=="\n";
                    i++;continue;
                }
                const start=i++;
                while(i<text.length&&!space(text[i]))i++;
                emit(apply(slice,text,[start,i]));
            }
        }
        // Walk the light tree without consulting the live value of a field.
        let id=rootId;
        for(;;){
            const kind=native("kind",id);
            let child=null;
            if(kind===3&&visible[native("parent",id)]){
                const text=native("text",id);
                if(pre)emit(text);else words(text);
            }
            if(kind===1){
                const name=native("localName",id);
                const display=computed?native("computed",id,"get","display"):"";
                const hidden=computed?(!display||display==="none"):native("getAttribute",id,"hidden")!==null;
                if(id===rootId&&hidden)return native("text",id);
                if(!hidden&&name!=="script"&&name!=="style"&&name!=="template"){
                    const visibility=computed?native("computed",id,"get","visibility"):"";
                    visible[id]=visibility!=="hidden"&&visibility!=="collapse";
                    const block=display?display==="block"||display==="list-item"||display==="table-row"||
                        display==="table"||display==="table-caption"||display==="flex"||display==="grid":blocks[name];
                    if(block&&visible[id]&&id!==rootId){ends[id]=name==="p"?2:1;line(ends[id]);}
                    if(name==="pre"){pre++;preformatted[id]=true;}
                    if(name==="br"&&visible[id])emit("\n");
                    else child=native("firstChild",id,0);
                }
            }
            if(child!==null){id=child;continue;}
            while(id!==rootId){
                if(ends[id])line(ends[id]);
                if(preformatted[id])pre--;
                const next=native("next",id,0);
                if(next!==null){id=next;break;}
                id=native("parent",id);
            }
            if(id===rootId)return apply(joinParts,parts,[""]);
        }
    }
    const hasBreak=String.prototype.includes;
    class HTMLElement extends Element {
        focus(options=undefined) {
            const id=htmlId(this);
            if(options!=null && typeof options!=="object" && typeof options!=="function")
                throw new BadReceiver("Expected focus options");
            const prevent=!!options?.preventScroll;
            if(!forms.blocked(id))native("window","focus",id,+prevent);
        }
        blur(){native("window","blur",htmlId(this));}
        click() {
            const id=htmlId(this);
            forms.synthetic(this,new PointerEvent("click",{__proto__:null,view:window,
                pointerId:-1,bubbles:true,cancelable:true,composed:true}),id);
        }
        get innerText(){return innerTextOf(htmlId(this));}
        set innerText(v){
            const id=htmlId(this), text=v===null?"":string(v);
            const multiline=apply(hasBreak,text,["\n"])||apply(hasBreak,text,["\r"]);
            edit(multiline?"setInnerText":"setText",id,text);
        }
        get tabIndex() {
            const id=htmlId(this), value=native("getAttribute",id,"tabindex");
            if(value!==null) {
                let i=0;
                while(i<value.length && space(value[i])) i++;
                const c=apply(charCode,value,[i]);
                if(c===43 || c===45 || (c>=48 && c<=57)) {
                    const n=decimal(value,10);
                    if(n>=-2147483648 && n<=2147483647)return n|0;
                }
            }
            const name=native("localName",id);
            if(name==="a" || name==="area") return native("getAttribute",id,"href")===null?-1:0;
            if(name==="input") {
                const type=native("getAttribute",id,"type");
                return type && type.length===6 && apply(lower,type,[])==="hidden"?-1:0;
            }
            return name==="button" || name==="select" || name==="textarea" || name==="iframe" ||
                name==="summary" || name==="object" ? 0 : -1;
        }
        set tabIndex(value) {edit("setAttribute",htmlId(this),"tabindex",stringify(value>>0));}
        get hidden() {
            const value=native("getAttribute",htmlId(this),"hidden");
            if(value===null) return false;
            return value.length===11 && apply(lower,value,[])==="until-found"?"until-found":true;
        }
        set hidden(value) {
            const id=htmlId(this);
            if(value!=null && typeof value!=="boolean" && typeof value!=="number") value=string(value);
            if(!value) edit("removeAttribute",id,"hidden");
            else {
                const until=typeof value==="string" && value.length===11 && apply(lower,value,[])==="until-found";
                edit("setAttribute",id,"hidden",until?"until-found":"");
            }
        }
        get title() {return native("getAttribute",htmlId(this),"title")??"";}
        set title(value) {edit("setAttribute",htmlId(this),"title",string(value));}
        get lang() {return native("getAttribute",htmlId(this),"lang")??"";}
        set lang(value) {edit("setAttribute",htmlId(this),"lang",string(value));}
        get dir() {
            const text=native("getAttribute",htmlId(this),"dir");
            if(!text || text.length>4) return "";
            const value=apply(lower,text,[]);
            return value==="auto" || value==="rtl" || value==="ltr" ? value : "";
        }
        set dir(value) {edit("setAttribute",htmlId(this),"dir",string(value));}
        constructor() {
            const def=apply(get,byConstructor,[new.target]);
            if(!def) throw new BadReceiver("Illegal constructor");
            if(building && building.def===def) {
                if(building.used) throw new BadReceiver("Already constructed");
                building.used=true;
                return setPrototype(building.node,def.prototype);
            }
            const node=wrap(nodeResult(native("element",root,def.name)));
            apply(weakSet,instances,[node,def]);
            return setPrototype(node,def.prototype);
        }
    }
    function checkRegistry(that) {
        if(that!==customElements) throw new BadReceiver("Illegal invocation");
    }
    class CustomElementRegistry {
        constructor() {throw new BadReceiver("Illegal constructor");}
        define(name,ctor,options=undefined) {
            checkRegistry(this);
            if(arguments.length<2)throw new BadReceiver("Expected a name and constructor");
            name=string(name);
            if(typeof ctor!=="function" || (options!=null && options.extends!==undefined))
                throw new BadReceiver("Expected an autonomous element constructor");
            if(!validName(name)) throw new Failure("Invalid custom element name","SyntaxError");
            if(defining || apply(get,registry,[name]) || apply(get,byConstructor,[ctor]))
                throw new Failure("Duplicate or nested definition","NotSupportedError");
            defining=true;
            let def;
            try {
                // Verify constructability without invoking the page constructor.
                construct(new ProxyType(ctor,{__proto__:null,construct(){return {};}}),[]);
                const prototype=ctor.prototype;
                if(!prototype || (typeof prototype!=="object" && typeof prototype!=="function"))
                    throw new BadReceiver("Expected an element prototype");
                function callback(key) {
                    const fn=prototype[key];
                    if(fn!==undefined && typeof fn!=="function") throw new BadReceiver("Expected callback");
                    return fn;
                }
                const connected=callback("connectedCallback"), disconnected=callback("disconnectedCallback");
                const attribute=callback("attributeChangedCallback"), observed=create(null);
                if(attribute) {
                    const names=ctor.observedAttributes;
                    if(names!==undefined) for(const entry of names) observed[string(entry)]=true;
                }
                def={__proto__:null,name,ctor,prototype,connected,disconnected,attribute,observed};
            } finally {defining=false;}
            apply(put,registry,[name,def]);
            apply(put,byConstructor,[ctor,def]);
            defined=true;
            const list=nullArray([],null);
            candidates(root,"upgrade",list,def);
            const pending=apply(get,waiting,[name]);
            if(pending) {
                apply(erase,waiting,[name]);
                pending.resolve(ctor);
            }
            flushCustom(list);
        }
        get(name) {
            checkRegistry(this);
            const def=apply(get,registry,[string(name)]);
            return def && def.ctor;
        }
        getName(ctor) {
            checkRegistry(this);
            const def=apply(get,byConstructor,[ctor]);
            return def?def.name:null;
        }
        whenDefined(name) {
            checkRegistry(this);
            name=string(name);
            const pending=apply(get,waiting,[name]);
            if(pending) return pending.promise;
            const next=create(null);
            next.promise=new ResultPromise((resolve,reject)=>{
                if(!validName(name)) reject(new Failure("Invalid custom element name","SyntaxError"));
                else {
                    const def=apply(get,registry,[name]);
                    if(def) resolve(def.ctor);
                    else {next.resolve=resolve;apply(put,waiting,[name,next]);}
                }
            });
            return next.promise;
        }
        upgrade(node) {
            checkRegistry(this);
            upgradeTree(nodeId(node));
        }
    }
    const customElements=create(CustomElementRegistry.prototype);
    define(window,"customElements",{value:customElements,configurable:true,enumerable:true});
    define(window,"CustomElementRegistry",{value:CustomElementRegistry,configurable:true,writable:true});
    function detailsId(node) {
        const id=htmlId(node);
        if(native("localName",id)!=="details")throw new BadReceiver("Expected details");
        return id;
    }
    class HTMLDetailsElement extends HTMLElement {
        get open(){return native("getAttribute",detailsId(this),"open")!==null;}
        set open(value){edit("toggleAttribute",detailsId(this),"open",value?1:0);}
    }
    class HTMLTemplateElement extends HTMLElement {
        get content(){return wrap(native("templateContent",receiver(this)));}
    }
    function scriptId(node) {
        const id=htmlId(node);
        if(native("localName",id)!=="script")throw new BadReceiver("Expected script");
        return id;
    }
    class HTMLScriptElement extends HTMLElement {
        get src(){
            const raw=native("getAttribute",scriptId(this),"src"), base=native("baseURI");
            if(raw===null) return "";
            return base===null?raw:native("url","join",raw,base)??raw;
        }
        set src(value){edit("setAttribute",scriptId(this),"src",string(value));}
        get type(){return native("getAttribute",scriptId(this),"type")??"";}
        set type(value){edit("setAttribute",scriptId(this),"type",string(value));}
        get async(){
            const id=scriptId(this), script=apply(weakGet,createdScripts,[this]);
            return !!script?.forceAsync || native("getAttribute",id,"async")!==null;
        }
        set async(value){
            const id=scriptId(this), script=apply(weakGet,createdScripts,[this]);
            if(script) script.forceAsync=false;
            edit("toggleAttribute",id,"async",value?1:0);
        }
        get defer(){return native("getAttribute",scriptId(this),"defer")!==null;}
        set defer(value){edit("toggleAttribute",scriptId(this),"defer",value?1:0);}
        get crossOrigin(){
            const value=native("getAttribute",scriptId(this),"crossorigin");
            if(value===null) return null;
            return apply(lower,value,[])==="use-credentials"?"use-credentials":"anonymous";
        }
        set crossOrigin(value){
            const id=scriptId(this);
            if(value==null) edit("removeAttribute",id,"crossorigin");
            else edit("setAttribute",id,"crossorigin",string(value));
        }
        get integrity(){return native("getAttribute",scriptId(this),"integrity")??"";}
        set integrity(value){edit("setAttribute",scriptId(this),"integrity",string(value));}
    }
    function htmlTagId(node,name) {
        const id=htmlId(node);
        if(native("localName",id)!==name)throw new BadReceiver("Illegal invocation");
        return id;
    }
    function reflectedURL(node,tag,key) {
        const raw=native("getAttribute",htmlTagId(node,tag),key);
        if(raw===null)return "";
        const base=native("baseURI");
        return base===null?raw:native("url","join",raw,base)??raw;
    }
    class HTMLAnchorElement extends HTMLElement {
        get href(){return reflectedURL(this,"a","href");}
        set href(value){edit("setAttribute",htmlTagId(this,"a"),"href",string(value));}
        get target(){return native("getAttribute",htmlTagId(this,"a"),"target")??"";}
        set target(value){edit("setAttribute",htmlTagId(this,"a"),"target",string(value));}
        get rel(){return native("getAttribute",htmlTagId(this,"a"),"rel")??"";}
        set rel(value){edit("setAttribute",htmlTagId(this,"a"),"rel",string(value));}
        toString(){return reflectedURL(this,"a","href");}
    }
    class HTMLLabelElement extends HTMLElement {
        get htmlFor(){return native("getAttribute",htmlTagId(this,"label"),"for")??"";}
        set htmlFor(value){edit("setAttribute",htmlTagId(this,"label"),"for",string(value));}
    }
    class HTMLSourceElement extends HTMLElement {
        get srcset(){return native("getAttribute",htmlTagId(this,"source"),"srcset")??"";}
        set srcset(value){edit("setAttribute",htmlTagId(this,"source"),"srcset",string(value));}
    }
    class HTMLImageElement extends HTMLElement {
        get src(){return reflectedURL(this,"img","src");}
        set src(value){edit("setAttribute",htmlTagId(this,"img"),"src",string(value));}
        get srcset(){return native("getAttribute",htmlTagId(this,"img"),"srcset")??"";}
        set srcset(value){edit("setAttribute",htmlTagId(this,"img"),"srcset",string(value));}
        get alt(){return native("getAttribute",htmlTagId(this,"img"),"alt")??"";}
        set alt(value){edit("setAttribute",htmlTagId(this,"img"),"alt",string(value));}
    }
    class HTMLSelectElement extends HTMLElement {}
    class HTMLTextAreaElement extends HTMLElement {}
    class HTMLOptionElement extends HTMLElement {}
    class HTMLDivElement extends HTMLElement {}
    class HTMLBodyElement extends HTMLElement {}
    class HTMLDialogElement extends HTMLElement {}
    class HTMLOListElement extends HTMLElement {}
    class HTMLStyleElement extends HTMLElement {}
    class HTMLSpanElement extends HTMLElement {}
    class HTMLHeadElement extends HTMLElement {}
    class HTMLHtmlElement extends HTMLElement {}
    class HTMLLinkElement extends HTMLElement {
        get href(){return reflectedURL(this,"link","href");}
        set href(value){edit("setAttribute",htmlTagId(this,"link"),"href",string(value));}
        get rel(){return native("getAttribute",htmlTagId(this,"link"),"rel")??"";}
        set rel(value){edit("setAttribute",htmlTagId(this,"link"),"rel",string(value));}
        get crossOrigin(){
            const value=native("getAttribute",htmlTagId(this,"link"),"crossorigin");
            if(value===null) return null;
            return apply(lower,value,[])==="use-credentials"?"use-credentials":"anonymous";
        }
        set crossOrigin(value){
            const id=htmlTagId(this,"link");
            if(value==null) edit("removeAttribute",id,"crossorigin");
            else edit("setAttribute",id,"crossorigin",string(value));
        }
    }
    class HTMLMetaElement extends HTMLElement {
        get content(){return native("getAttribute",htmlTagId(this,"meta"),"content")??"";}
        set content(value){edit("setAttribute",htmlTagId(this,"meta"),"content",string(value));}
        get name(){return native("getAttribute",htmlTagId(this,"meta"),"name")??"";}
        set name(value){edit("setAttribute",htmlTagId(this,"meta"),"name",string(value));}
        get httpEquiv(){return native("getAttribute",htmlTagId(this,"meta"),"http-equiv")??"";}
    }
    const htmlTypes={__proto__:null,
        select:HTMLSelectElement,textarea:HTMLTextAreaElement,option:HTMLOptionElement,
        div:HTMLDivElement,body:HTMLBodyElement,dialog:HTMLDialogElement,ol:HTMLOListElement,
        style:HTMLStyleElement,span:HTMLSpanElement,head:HTMLHeadElement,html:HTMLHtmlElement,
        link:HTMLLinkElement,meta:HTMLMetaElement
    };
    for(const tag in htmlTypes) {
        const type=htmlTypes[tag];
        define(window,type.name,{value:type,configurable:true,writable:true});
    }
    class HTMLIFrameElement extends HTMLElement {}
    class HTMLInputElement extends HTMLElement {
        get alt(){return native("getAttribute",inputId(this),"alt")??"";}
        set alt(value){edit("setAttribute",inputId(this),"alt",string(value));}
        get value() {return native("value",inputId(this));}
        set value(value) {edit("setValue",inputId(this),value===null?"":string(value));}
        get checked() {return native("checked",inputId(this));}
        set checked(value) {native("setChecked",inputId(this),value?1:0);}
    }
    const canvasEnabled=native("canvasEnabled");
    let CanvasElement;
    if(canvasEnabled) {
        const contexts=new WeakTable(), drawings=new WeakTable(), images=new WeakTable();
        const finite=Number.isFinite, trunc=Math.trunc, round=Math.round;
        const range=RangeError, clamped=Uint8ClampedArray;
        const asText=Number.prototype.toString, hex=String.prototype.padStart;
        const typed=Object.getPrototypeOf(clamped.prototype);
        const count=readOwn(typed,"length").get, tag=readOwn(typed,Symbol.toStringTag).get;
        function call(id,op,a,b,c,d,e) {return native("canvas",id,op,a,b,c,d,e);}
        function canvasId(owner) {
            const id=receiver(owner);
            if(!call(id,"is")) throw new BadReceiver("Expected a canvas");
            return id;
        }
        function size(w,h) {
            if(!w||!h)throw new Failure("Empty image","IndexSizeError");
            if(w<=0 || h<=0 || w>4096 || h>4096 || w*h>2097152 || !finite(w*h))
                throw new range("Invalid image size");
        }
        class ImageData {
            constructor(data,width,height=undefined) {
                if(arguments.length<2)throw new BadReceiver("Expected image dimensions");
                let bytes,w,h;
                if(data!=null && typeof data==="object" && apply(tag,data,[])==="Uint8ClampedArray") {
                    w=width>>>0;
                    const n=native("blob","size",data);
                    h=height===undefined?n/(4*w):height>>>0;
                    size(w,h);
                    if(h!==trunc(h) || n!==4*w*h) throw new Failure("Image length mismatch","IndexSizeError");
                    bytes=data;
                } else {
                    w=data>>>0;h=width>>>0;
                    size(w,h);
                    bytes=new clamped(4*w*h);
                }
                apply(weakSet,images,[this,{bytes,w,h}]);
            }
            get width(){return image(this).w;}
            get height(){return image(this).h;}
            get data(){return image(this).bytes;}
        }
        function image(object) {
            const s=apply(weakGet,images,[object]);
            if(!s) throw new BadReceiver("Expected ImageData");
            return s;
        }
        function drawing(object) {
            const s=apply(weakGet,drawings,[object]);
            if(!s) throw new BadReceiver("Expected a context");
            return s;
        }
        const Doubles=Float64Array, sin=Math.sin, cos=Math.cos, tan=Math.tan;
        const abs=Math.abs, ceil=Math.ceil, turn=2*Math.PI;
        function context(object) {
            const s=drawing(object);
            const serial=call(s.id,"context");
            if(!serial) throw new range("Canvas limit exceeded");
            if(serial!==s.serial) {
                s.serial=serial;
                s.saved=nullArray([],null);
                s.path=nullArray([],null);
                s.paint={fill:255,stroke:255,alpha:1,width:1,cap:"butt",join:"miter",limit:10,
                         dash:nullArray([],null),offset:0,a:1,b:0,c:0,d:1,e:0,f:0};
            }
            return s;
        }
        function colorText(rgba) {
            const alpha=rgba&255;
            if(alpha===255) return "#"+apply(hex,apply(asText,rgba>>>8,[16]),[6,"0"]);
            return "rgba("+(rgba>>>24)+", "+((rgba>>>16)&255)+", "+((rgba>>>8)&255)+", "+round(alpha*1000/255)/1000+")";
        }
        function style(object,name,value) {
            drawing(object);
            const text=string(value), s=context(object);
            if(text.length>256) return;
            const c=call(s.id,"color",text);
            if(c!==null) s.paint[name]=c;
        }
        function color(p,stroke) {
            const rgba=stroke?p.stroke:p.fill;
            return (rgba>>>8)*256+round((rgba&255)*p.alpha);
        }
        function matrix(p,a,b,c,d,e,f) {
            if(finite(a)&&finite(b)&&finite(c)&&finite(d)&&finite(e)&&finite(f)) {
                p.a=a;p.b=b;p.c=c;p.d=d;p.e=e;p.f=f;
            }
        }
        function multiply(object,a,b,c,d,e,f) {
            const p=context(object).paint;
            matrix(p,p.a*a+p.c*b,p.b*a+p.d*b,p.a*c+p.c*d,p.b*c+p.d*d,
                p.a*e+p.c*f+p.e,p.b*e+p.d*f+p.f);
        }
        function numbers(args,n) {
            if(args.length<n) throw new BadReceiver("Missing coordinates");
            let ok=true;
            for(let i=0;i<n;i++) {
                args[i]=+args[i];
                if(!finite(args[i])) ok=false;
            }
            return ok;
        }

        // Packed numeric commands use device coordinates at insertion.
        function room(path,words) {
            if(path.length+words>16384) throw new range("Canvas path too long");
        }
        function point(path,p,x,y) {
            path[path.length]=p.a*x+p.c*y+p.e;
            path[path.length]=p.b*x+p.d*y+p.f;
        }
        function segment(object,op,args) {
            drawing(object);
            const n=op<2?2:2*op;
            if(!numbers(args,n)) return;
            const s=context(object), path=s.path;
            if(!path.length && op===1) op=0;
            room(path,n+1+(!path.length && op>1?3:0));
            if(!path.length && op>1) {
                path[0]=0;
                point(path,s.paint,args[0],args[1]);
            }
            path.closable=op!==0;
            path[path.length]=op;
            for(let i=0;i<n;i+=2) point(path,s.paint,args[i],args[i+1]);
        }
        function ellipse(object,x,y,rx,ry,angle,start,end,reverse) {
            if(!finite(x)||!finite(y)||!finite(rx)||!finite(ry)||!finite(angle)||!finite(start)||!finite(end)) return;
            if(rx<0 || ry<0) throw new Failure("Negative radius","IndexSizeError");
            const s=context(object), path=s.path, p=s.paint;
            const dir=reverse?-1:1;
            let sweep=dir*(end-start);
            start%=turn;
            if(sweep>=turn) sweep=turn;
            else if(sweep<0) {
                sweep=dir*(end%turn-start)%turn;
                if(sweep<0) sweep+=turn;
            }
            const parts=ceil(8*sweep/turn);
            room(path,3+7*parts);
            const a=rx*cos(angle), b=rx*sin(angle), c=-ry*sin(angle), d=ry*cos(angle);
            function add(u,v) {point(path,p,x+a*u+c*v,y+b*u+d*v);}
            let u=cos(start), v=sin(start);
            path.closable=!!path.length || parts>0;
            path[path.length]=path.length?1:0;
            add(u,v);
            if(!parts) return;
            const step=dir*sweep/parts, k=4/3*tan(step/4);
            for(let i=1;i<=parts;i++) {
                path[path.length]=3;
                add(u-k*v,v+k*u);
                const t=i===parts && sweep===turn?start:start+i*step;
                u=cos(t);v=sin(t);
                add(u+k*v,v-k*u);
                add(u,v);
            }
        }
        function draw(s,path,mode) {
            if(!path.length) return;
            const p=s.paint;
            let pen;
            if(mode===2) {
                const data=nullArray([p.a,p.b,p.c,p.d,p.width,p.cap==="round"?1:p.cap==="square"?2:0,
                    p.join==="round"?1:p.join==="bevel"?2:0,p.limit,p.offset],null);
                for(let i=0;i<p.dash.length;i++) data[data.length]=p.dash[i];
                pen=new Doubles(data);
            }
            call(s.id,"path",mode,color(p,mode===2),new Doubles(path),pen);
        }
        function rectangle(object,mode,args) {
            drawing(object);
            if(!numbers(args,4)) return;
            const x=args[0], y=args[1], w=args[2], h=args[3];
            const s=context(object), p=s.paint;
            if(mode===2 && !w && !h) return;
            if((mode===0 || mode===3) && !p.b && !p.c) {
                const left=x*p.a+p.e,top=y*p.d+p.f,right=left+w*p.a,bottom=top+h*p.d;
                if(finite(left) && finite(top) && finite(right) && finite(bottom))
                    call(s.id,mode===3?"clear":"fill",round(left),round(top),round(right),round(bottom),color(p,false));
                return;
            }
            const path=mode===-1?s.path:nullArray([],null);
            room(path,13);
            path[path.length]=0;point(path,p,x,y);
            path[path.length]=1;point(path,p,x+w,y);
            path[path.length]=1;point(path,p,x+w,y+h);
            path[path.length]=1;point(path,p,x,y+h);
            path[path.length]=4;
            path.closable=false;
            if(mode!==-1) draw(s,path,mode);
        }
        class CanvasRenderingContext2D {
            constructor(){throw new BadReceiver("Illegal constructor");}
            get canvas(){return drawing(this).owner;}
            get fillStyle(){return colorText(context(this).paint.fill);}
            set fillStyle(value){style(this,"fill",value);}
            get strokeStyle(){return colorText(context(this).paint.stroke);}
            set strokeStyle(value){style(this,"stroke",value);}
            get globalAlpha(){return context(this).paint.alpha;}
            set globalAlpha(value) {
                drawing(this);
                const n=+value, s=context(this);
                if(n>=0 && n<=1) s.paint.alpha=n;
            }
            get lineWidth(){return context(this).paint.width;}
            set lineWidth(value) {
                drawing(this);
                const n=+value, p=context(this).paint;
                if(n>0 && finite(n)) p.width=n;
            }
            get miterLimit(){return context(this).paint.limit;}
            set miterLimit(value) {
                drawing(this);
                const n=+value, p=context(this).paint;
                if(n>0 && finite(n)) p.limit=n;
            }
            get lineJoin(){return context(this).paint.join;}
            set lineJoin(value) {
                drawing(this);
                const v=string(value), p=context(this).paint;
                if(v==="miter" || v==="round" || v==="bevel") p.join=v;
            }
            get lineCap(){return context(this).paint.cap;}
            set lineCap(value) {
                drawing(this);
                const v=string(value), p=context(this).paint;
                if(v==="butt" || v==="round" || v==="square") p.cap=v;
            }
            get lineDashOffset(){return context(this).paint.offset;}
            set lineDashOffset(value) {
                drawing(this);
                const n=+value, p=context(this).paint;
                if(finite(n)) p.offset=n;
            }
            setLineDash(values) {
                drawing(this);
                const a=nullArray([],null);
                for(const v of values) {
                    if(a.length>=64) throw new range("Canvas dash pattern too long");
                    const n=+v;
                    if(n<0 || !finite(n)) return;
                    a[a.length]=n;
                }
                const len=a.length;
                if(len%2) {
                    if(len>32) throw new range("Canvas dash pattern too long");
                    for(let i=0;i<len;i++) a[a.length]=a[i];
                }
                context(this).paint.dash=a;
            }
            getLineDash(){
                const d=context(this).paint.dash, a=nullArray([],null);
                for(let i=0;i<d.length;i++) a[i]=d[i];
                return nullArray(a,proto);
            }
            save(){
                const s=context(this);
                if(s.saved.length>=64) throw new range("Too many canvas states");
                s.saved[s.saved.length]={...s.paint};
            }
            restore(){
                const s=context(this), a=s.saved;
                if(a.length){s.paint=a[a.length-1];a.length--;}
            }
            scale(x,y){
                drawing(this);
                if(numbers(arguments,2)) multiply(this,arguments[0],0,0,arguments[1],0,0);
            }
            translate(x,y){
                drawing(this);
                if(numbers(arguments,2)) multiply(this,1,0,0,1,arguments[0],arguments[1]);
            }
            rotate(angle){
                drawing(this);
                if(!numbers(arguments,1)) return;
                angle=arguments[0];
                const u=cos(angle),v=sin(angle);
                multiply(this,u,v,-v,u,0,0);
            }
            transform(a,b,c,d,e,f) {
                drawing(this);
                if(numbers(arguments,6)) multiply(this,arguments[0],arguments[1],arguments[2],arguments[3],arguments[4],arguments[5]);
            }
            getTransform(){
                const p=context(this).paint;
                return {a:p.a,b:p.b,c:p.c,d:p.d,e:p.e,f:p.f};
            }
            setTransform(a,b,c,d,e,f) {
                drawing(this);
                if(arguments.length<=1) {
                    if(a==null) {matrix(context(this).paint,1,0,0,1,0,0);return;}
                    if(typeof a!=="object" && typeof a!=="function") throw new BadReceiver("Expected matrix");
                    const {a:x=1,b:y=0,c:u=0,d:v=1,e:i=0,f:j=0}=a;
                    const values=[+x,+y,+u,+v,+i,+j];
                    matrix(context(this).paint,values[0],values[1],values[2],values[3],values[4],values[5]);
                } else if(numbers(arguments,6)) {
                    matrix(context(this).paint,arguments[0],arguments[1],arguments[2],arguments[3],arguments[4],arguments[5]);
                }
            }
            resetTransform(){matrix(context(this).paint,1,0,0,1,0,0);}
            fillRect(x,y,w,h){rectangle(this,0,arguments);}
            clearRect(x,y,w,h){rectangle(this,3,arguments);}
            strokeRect(x,y,w,h){rectangle(this,2,arguments);}
            beginPath(){context(this).path=nullArray([],null);}
            moveTo(x,y){segment(this,0,arguments);}
            lineTo(x,y){segment(this,1,arguments);}
            quadraticCurveTo(a,b,x,y){segment(this,2,arguments);}
            bezierCurveTo(a,b,c,d,x,y){segment(this,3,arguments);}
            closePath(){
                const path=context(this).path;
                if(path.closable){room(path,1);path[path.length]=4;path.closable=false;}
            }
            rect(x,y,w,h){rectangle(this,-1,arguments);}
            arc(x,y,r,start,end,reverse=false){
                drawing(this);
                if(!numbers(arguments,5)) return;
                ellipse(this,arguments[0],arguments[1],arguments[2],arguments[2],0,arguments[3],arguments[4],reverse);
            }
            ellipse(x,y,rx,ry,angle,start,end,reverse=false){
                drawing(this);
                if(!numbers(arguments,7)) return;
                ellipse(this,arguments[0],arguments[1],arguments[2],arguments[3],arguments[4],arguments[5],arguments[6],reverse);
            }
            fill(rule="nonzero"){
                drawing(this);
                rule=string(rule);
                if(rule!=="evenodd" && rule!=="nonzero") throw new BadReceiver("Invalid fill rule");
                const s=context(this);
                draw(s,s.path,rule==="evenodd"?1:0);
            }
            stroke(){
                const s=context(this);
                draw(s,s.path,2);
            }
            createImageData(w,h){
                context(this);
                if(!arguments.length)throw new BadReceiver("Expected image or dimensions");
                if(arguments.length===1) {
                    const a=image(w);
                    return new ImageData(a.w,a.h);
                }
                return new ImageData(w>>>0,h>>>0);
            }
            getImageData(x,y,w,h){
                drawing(this);
                if(arguments.length<4)throw new BadReceiver("Expected image rectangle");
                x=x|0;y=y|0;w=w|0;h=h|0;
                if(w<0){x+=w;w=-w;}
                if(h<0){y+=h;h=-h;}
                size(w,h);
                const bytes=call(context(this).id,"read",x,y,w,h);
                return new ImageData(new clamped(bytes),w,h);
            }
            drawImage(source,x,y){
                drawing(this);
                const id=canvasId(source), n=arguments.length;
                if(n!==3 && n!==5 && n!==9) throw new BadReceiver("Expected a canvas and rectangles");
                let valid=true;
                for(let i=1;i<n;i++){
                    arguments[i]=+arguments[i];
                    if(!finite(arguments[i])) valid=false;
                }
                if(!valid) return;
                const s=context(this), p=s.paint;
                const w=call(id,"width"),h=call(id,"height");
                const data=nullArray([0,0,w,h,0,0,w,h,p.a,p.b,p.c,p.d,p.e,p.f,p.alpha],null);
                for(let i=1;i<n;i++) data[(n===9?0:4)+i-1]=arguments[i];
                call(s.id,"drawImage",id,new Doubles(data));
            }
            putImageData(value,x,y){
                drawing(this);
                if(arguments.length!==3) throw new BadReceiver("Expected image and position");
                const a=image(value);
                x=x|0;y=y|0;
                if(apply(count,a.bytes,[])!==4*a.w*a.h) throw new Failure("Detached ImageData","InvalidStateError");
                call(context(this).id,"put",x,y,a.w,a.h,a.bytes);
            }
        }
        class HTMLCanvasElement extends HTMLElement {
            constructor(){throw new BadReceiver("Illegal constructor");}
            get width(){return call(canvasId(this),"width");}
            get height(){return call(canvasId(this),"height");}
            set width(value){edit("setAttribute",canvasId(this),"width",stringify(value>>>0));}
            set height(value){edit("setAttribute",canvasId(this),"height",stringify(value>>>0));}
            getContext(type){
                const id=canvasId(this);
                if(!arguments.length) throw new BadReceiver("Expected context type");
                if(string(type)!=="2d" || !call(id,"context")) return null;
                let c=apply(weakGet,contexts,[this]);
                if(!c) {
                    c=create(CanvasRenderingContext2D.prototype);
                    apply(weakSet,drawings,[c,{__proto__:null,id,owner:this,serial:0,paint:null,saved:null}]);
                    apply(weakSet,contexts,[this,c]);
                }
                return c;
            }
        }
        CanvasElement=HTMLCanvasElement;
        for(const type of [HTMLCanvasElement,CanvasRenderingContext2D,ImageData]){
            define(type.prototype,Symbol.toStringTag,{value:type.name,configurable:true});
            define(window,type.name,{value:type,configurable:true,writable:true});
        }
    }
    let hasInert=false;
    function nodeDocument(id) {
        if(!hasInert)return document;
        const top=apply(get,wrappers,[treeRoot(id,true)]);
        if(!top)return document;
        const s=nodeState(top);
        return s.kind===Document?top:s.owner||document;
    }
    // A subtree inherits its document from its root. Only its detached
    // root needs a remembered owner. Moving it releases that reference.
    function maintainOwners(start,end) {
        for(let i=start;i<end;i++) {
            const target=native("record",i,"ownerTarget");
            if(target===-1)continue;
            const owner=target===null?document:nodeDocument(target);
            if(owner!==document)for(let j=0;;j++) {
                const id=native("record",i,"removed",j);
                if(id===null)break;
                if(native("parent",id)===null)nodeState(wrap(id)).owner=owner;
            }
            for(let j=0;;j++) {
                const id=native("record",i,"knownAdded",j);
                if(id===null)break;
                const node=id!==-1 && apply(get,wrappers,[id]);
                if(node && native("parent",id)!==null)nodeState(node).owner=null;
            }
        }
    }
    function createdIn(doc,id) {
        const node=wrap(id);
        if(doc!==document)nodeState(node).owner=doc;
        return node;
    }
    function inertDocument(markup) {
        // No observer can see this tree yet. Avoid custom element reactions.
        const html=nodeResult(native("element",root,"html"));
        nodeResult(native("parseHTML",html,"innerHTML",markup));
        const id=native("newFragment",root);
        nodeResult(native("insert",id,html,-1));
        const doc=create(Document.prototype);
        register(doc,id,Document);
        apply(put,wrappers,[id,doc]);
        hasInert=true;
        return doc;
    }
    function setTitle(scope,text) {
        let id=native("titleTarget",scope);
        if(id===undefined)return;
        if(id===null) {
            const head=native("head",scope);
            if(head===null)return;
            id=nodeResult(native("element",scope,"title"));
            edit("insert",head,id,-1);
        } else if(id===false) {
            const svg=native("firstChild",scope,1);
            const first=native("firstChild",svg,0);
            id=nodeResult(native("elementNS",scope,"title",svgURI));
            edit("insert",svg,id,first===null?-1:first);
        }
        edit("setText",id,text);
    }
    const parsers=new WeakTable();
    class DOMParser {
        constructor(){apply(weakSet,parsers,[this,DOMParser]);}
        parseFromString(markup,type) {
            if(apply(weakGet,parsers,[this])!==DOMParser)throw new BadReceiver("Illegal invocation");
            if(arguments.length<2)throw new BadReceiver("Expected markup and type");
            const text=string(markup);
            if(string(type)!=="text/html")throw new BadReceiver("Expected text/html");
            return inertDocument(text);
        }
    }
    class DOMImplementation {
        constructor(){throw new BadReceiver("Illegal constructor");}
        createHTMLDocument(title) {
            if(apply(weakGet,parsers,[this])!==DOMImplementation)throw new BadReceiver("Illegal invocation");
            const text=title===undefined?undefined:string(title);
            const doc=inertDocument("");
            if(text!==undefined)setTitle(nodeId(doc),text);
            return doc;
        }
    }
    for(const type of [DOMParser,DOMImplementation])
        define(window,type.name,{value:type,configurable:true,writable:true});
    let readyState="interactive";
    function createdHTML(node) {
        const local=native("localName",nodeId(node));
        if(local==="script") {
            hasScripts=true;
            apply(weakSet,createdScripts,[node,{__proto__:null,fresh:true,forceAsync:true}]);
        }
        const def=defined && apply(get,registry,[local]);
        return def?upgradeOne(node,def,true):node;
    }
    const NodeFilter=()=>{throw new BadReceiver("Illegal invocation")};
    const walkers=new WeakMap();
    constant(NodeFilter,"FILTER_ACCEPT",1);
    constant(NodeFilter,"FILTER_REJECT",2);
    constant(NodeFilter,"FILTER_SKIP",3);
    constant(NodeFilter,"SHOW_ALL",0xffffffff);
    let showBit=1;
    for(const name of ["ELEMENT","ATTRIBUTE","TEXT","CDATA_SECTION","ENTITY_REFERENCE","ENTITY",
                       "PROCESSING_INSTRUCTION","COMMENT","DOCUMENT","DOCUMENT_TYPE","DOCUMENT_FRAGMENT","NOTATION"]) {
        constant(NodeFilter,"SHOW_"+name,showBit);
        showBit*=2;
    }
    function walker(object) {
        const w=apply(weakGet,walkers,[object]);
        if(!w)throw new BadReceiver("Expected a TreeWalker");
        return w;
    }
    // Read links again after each filter call. A filter can move the
    // node or change the walker's current node.
    function walkParent(n) {return wrap(native("parent",nodeId(n)));}
    function walkChild(n,back) {return wrap(native(back?"lastChild":"firstChild",nodeId(n),0));}
    function walkSibling(n,back) {return wrap(native(back?"previous":"next",nodeId(n),0));}
    function walkFilter(w,n) {
        if(w.active)throw new Failure("Active node filter","InvalidStateError");
        const s=nodeState(n), type=s.kind===Document?9:native("kind",s.id);
        if(!(w.mask & (1<<(type-1))))return 3;
        const f=w.filter;
        if(f===null)return 1;
        w.active=true;
        try {
            return (typeof f==="function"?apply(f,undefined,[n]):f.acceptNode(n))&65535;
        } finally {w.active=false;}
    }
    function childOf(w,back) {
        let n=walkChild(w.current,back);
        while(n) {
            const result=walkFilter(w,n);
            if(result===1)return w.current=n;
            const child=result===3 && walkChild(n,back);
            if(child) {n=child;continue;}
            for(;;) {
                const sibling=walkSibling(n,back);
                if(sibling) {n=sibling;break;}
                n=walkParent(n);
                if(!n || n===w.root || n===w.current)return null;
            }
        }
        return null;
    }
    function siblingOf(w,back) {
        let n=w.current;
        if(n===w.root)return null;
        for(;;) {
            let sibling=walkSibling(n,back);
            while(sibling) {
                n=sibling;
                const result=walkFilter(w,n);
                if(result===1)return w.current=n;
                sibling=(result!==2 && walkChild(n,back)) || walkSibling(n,back);
            }
            n=walkParent(n);
            if(!n || n===w.root || walkFilter(w,n)===1)return null;
        }
    }
    class TreeWalker {
        constructor() {throw new BadReceiver("Illegal constructor");}
        get root() {return walker(this).root;}
        get whatToShow() {return walker(this).mask;}
        get filter() {return walker(this).filter;}
        get currentNode() {return walker(this).current;}
        set currentNode(value) {
            const w=walker(this);
            nodeState(value);
            w.current=value;
        }
        parentNode() {
            const w=walker(this);
            let n=w.current;
            while(n && n!==w.root) {
                n=walkParent(n);
                if(n && walkFilter(w,n)===1)return w.current=n;
            }
            return null;
        }
        firstChild() {return childOf(walker(this),false);}
        lastChild() {return childOf(walker(this),true);}
        previousSibling() {return siblingOf(walker(this),true);}
        nextSibling() {return siblingOf(walker(this),false);}
        previousNode() {
            const w=walker(this);
            let n=w.current;
            while(n!==w.root) {
                let sibling=walkSibling(n,true);
                while(sibling) {
                    n=sibling;
                    let result=walkFilter(w,n);
                    while(result!==2) {
                        const child=walkChild(n,true);
                        if(!child)break;
                        n=child;
                        result=walkFilter(w,n);
                    }
                    if(result===1)return w.current=n;
                    sibling=walkSibling(n,true);
                }
                if(n===w.root)return null;
                n=walkParent(n);
                if(!n)return null;
                if(walkFilter(w,n)===1)return w.current=n;
            }
            return null;
        }
        nextNode() {
            const w=walker(this);
            let n=w.current, result=1;
            for(;;) {
                let next=result!==2 && walkChild(n,false);
                while(!next) {
                    if(!n || n===w.root)return null;
                    next=walkSibling(n,false);
                    if(!next)n=walkParent(n);
                }
                n=next;
                result=walkFilter(w,n);
                if(result===1)return w.current=n;
            }
        }
    }
    define(TreeWalker.prototype,Symbol.toStringTag,{value:"TreeWalker",configurable:true});
    define(window,"TreeWalker",{value:TreeWalker,writable:true,configurable:true});
    define(window,"NodeFilter",{value:NodeFilter,writable:true,configurable:true});
    class Document extends ParentNode {
        createTreeWalker(root,whatToShow=0xffffffff,filter=null) {
            state(this,Document);
            nodeState(root);
            const mask=whatToShow>>>0;
            if(filter!==null && typeof filter!=="object" && typeof filter!=="function")
                throw new BadReceiver("Expected a node filter");
            const object=create(TreeWalker.prototype);
            apply(weakSet,walkers,[object,{root,current:root,mask,filter,active:false}]);
            return object;
        }
        get implementation() {
            const s=state(this,Document);
            if(!s.owner) {
                s.owner=create(DOMImplementation.prototype);
                apply(weakSet,parsers,[s.owner,DOMImplementation]);
            }
            return s.owner;
        }
        get activeElement() {
            const id=state(this,Document).id;
            if(id!==root)return wrap(native("body",id)??native("firstChild",id,1));
            const active=native("window","active");
            if(active!==null && !forms.blocked(active))return wrap(active);
            return wrap(native("body",id)??native("firstChild",id,1));
        }
        get currentScript() {
            return state(this,Document).id===root?wrap(native("currentScript")):null;
        }
        get defaultView() {return state(this,Document).id===root?window:null;}
        get readyState() {return state(this,Document).id===root?readyState:"complete";}
        createComment(data) {
            const id=state(this,Document).id;
            if(!arguments.length) throw new BadReceiver("Expected comment text");
            return createdIn(this,native("newComment",id,string(data)));
        }
        importNode(node,deep=false){
            state(this,Document);
            return copyNode(node,deep,this);
        }
        createDocumentFragment() {
            return createdIn(this,native("newFragment",state(this,Document).id));
        }
        constructor() {throw new BadReceiver("Illegal constructor");}
        createElement(name) {
            const id=state(this,Document).id;
            if(!arguments.length) throw new BadReceiver("Expected an element name");
            const node=createdIn(this,nodeResult(native("element",id,string(name))));
            return id===root?createdHTML(node):node;
        }
        createElementNS(namespace,name) {
            const id=state(this,Document).id;
            if(arguments.length<2) throw new BadReceiver("Expected namespace and name");
            const uri=namespace==null?"":string(namespace), qualified=string(name);
            const node=createdIn(this,nodeResult(native("elementNS",id,qualified,uri)));
            return uri===htmlURI && id===root?createdHTML(node):node;
        }
        createTextNode(data) {
            const id=state(this,Document).id;
            if(!arguments.length) throw new BadReceiver("Expected text");
            return createdIn(this,native("newText",id,string(data)));
        }
        querySelector(selector) {return select("first",state(this,Document).id,arguments);}
        querySelectorAll(selector) {return select("all",state(this,Document).id,arguments);}
        getElementsByClassName(name){state(this,Document);return tags(this,arguments,"class");}
        getElementsByName(name){state(this,Document);return tags(this,arguments,"name");}
        getElementsByTagName(name) {state(this,Document);return tags(this,arguments);}
        getElementById(id) {
            return wrap(native("id",state(this,Document).id,string(id)));
        }
        get documentElement() {return wrap(native("firstChild",state(this,Document).id,1));}
        get head() {return wrap(native("head",state(this,Document).id));}
        get body() {return wrap(native("body",state(this,Document).id));}
        get title() {return native("title",state(this,Document).id);}
        set title(value) {setTitle(state(this,Document).id,string(value));}
    }
    if(native("cookieEnabled")) {
        define(Document.prototype,"cookie",{
            configurable:true, enumerable:true,
            get(){return state(this,Document).id===root?native("cookie",0):"";},
            set(value){if(state(this,Document).id===root)native("cookie",1,string(value));}
        });
    }
    const document=create(Document.prototype);
    register(document,root,Document);
    register(window,null,EventTarget);
    apply(put,wrappers,[root,document]);
    const address=native("documentURL");
    if(address!==null) {
        const location=window.location, domain=location.hostname;
        define(Document.prototype,"domain",{__proto__:null,enumerable:true,configurable:true,get(){
            state(this,Document);
            return domain;
        }});
        const exposed={__proto__:null,enumerable:true,get(){
            state(this,Document);
            return location;
        }};
        if(native("hasHistory")) exposed.set={set(value){
            state(this,Document);
            location.href=value;
        }}.set;
        define(document,"location",exposed);
        for(const name of ["URL","documentURI","referrer"]) {
            define(Document.prototype,name,{enumerable:true,configurable:true,get(){
                state(this,Document);
                return name==="referrer"?"":native("documentURL");
            }});
        }
        define(Node.prototype,"baseURI",{enumerable:true,configurable:true,get(){
            nodeId(this);
            return native("baseURI");
        }});
    }
    window.self=window;
    window.window=window;
    for(const type of [Node,Element,HTMLElement,HTMLDetailsElement,HTMLIFrameElement,HTMLInputElement,HTMLScriptElement,HTMLTemplateElement,
                       HTMLAnchorElement,HTMLLabelElement,HTMLImageElement,HTMLSourceElement,Document,DocumentFragment,ShadowRoot,CharacterData,Text,Comment,DocumentType,NodeList,HTMLCollection])
        define(window,type.name,{value:type,configurable:true,writable:true});
    for(const target of [Node,Node.prototype]) {
        constant(target,"ELEMENT_NODE",1);
        constant(target,"TEXT_NODE",3);
        constant(target,"COMMENT_NODE",8);
        constant(target,"DOCUMENT_NODE",9);
        constant(target,"DOCUMENT_TYPE_NODE",10);
        constant(target,"DOCUMENT_FRAGMENT_NODE",11);
    }
    window.document=document;
    // The window owns motion. A request leaves this turn's snapshot intact.
    function scrollPage(self,args,kind) {
        if((self??window)!==window)throw new BadReceiver("Expected a window");
        scrollArgs(args,kind);
    }
    function scrollArgs(args,kind,id) {
        let x,y;
        if(args.length>1) {
            x=+args[0];
            y=+args[1];
        } else {
            const options=args[0];
            if(options==null)return;
            if(typeof options!=="object" && typeof options!=="function")throw new BadReceiver("Expected scroll options");
            scrollBehavior(options);
            const left=options.left;
            if(left!==undefined)x=+left;
            const top=options.top;
            if(top!==undefined)y=+top;
        }
        if(x!==undefined || y!==undefined)
            native("window",kind,x??0,y??0,(x===undefined?0:1)|(y===undefined?0:2),id);
    }
    function scrollBehavior(options) {
        const behavior=options.behavior;
        if(behavior!==undefined) {
            const value=string(behavior);
            if(value!=="auto" && value!=="instant" && value!=="smooth")
                throw new BadReceiver("Invalid scroll behavior");
        }
    }
    const scrolling={
        scrollTo(){scrollPage(this,arguments,"to");},
        scrollBy(){scrollPage(this,arguments,"by");}
    };
    window.scroll=window.scrollTo=scrolling.scrollTo;
    window.scrollBy=scrolling.scrollBy;
    for(const [name,axis] of [["scrollX","x"],["pageXOffset","x"],["scrollY","y"],["pageYOffset","y"]]) {
        define(window,name,{enumerable:true,configurable:true,get(){
            if((this??window)!==window)throw new BadReceiver("Expected a window");
            return native("window",axis);
        }});
    }
    Object.setPrototypeOf(window,EventTarget.prototype);
    for(const [name,value] of [["Attr",Attr],["NamedNodeMap",NamedNodeMap],
                               ["MutationObserver",MutationObserver],["MutationRecord",MutationRecord],["EventTarget",EventTarget],["Event",Event],["CustomEvent",CustomEvent],["ErrorEvent",ErrorEvent]]) {
        define(window,name,{value,writable:true,configurable:true});
    }
    for (const object of [Event,Event.prototype]) {
        constant(object,"NONE",0);
        constant(object,"CAPTURING_PHASE",1);
        constant(object,"AT_TARGET",2);
        constant(object,"BUBBLING_PHASE",3);
    }

    function dataRecord(x) {
        return x!==performance && !apply(weakGet,walkers,[x]) &&
               !apply(weakGet,states,[x]) && !apply(weakGet,events,[x]) &&
               !apply(weakGet,observerStates,[x]) && !apply(weakGet,boxes,[x]) &&
               !apply(weakGet,mapStates,[x]) && !apply(weakGet,attrStates,[x]) &&
               !apply(weakGet,tagLists,[x]) && apply(weakGet,listLengths,[x])===undefined;
    }

    // An independent graph for structuredClone and same-document history.
    const cloneData=(()=>{
        const keys=Object.keys, prototype=Object.getPrototypeOf, plain=Object.prototype;
        const date=Date, time=date.prototype.getTime, add=Set.prototype.add;
        const view=DataView, bytes=Uint8Array, copy=bytes.prototype.set;
        const typed=prototype(bytes.prototype), dv=view.prototype;
        const tag=readOwn(typed,Symbol.toStringTag).get;
        const backing=readOwn(typed,"buffer").get, offset=readOwn(typed,"byteOffset").get;
        const length=readOwn(typed,"length").get;
        const data=readOwn(dv,"buffer").get, start=readOwn(dv,"byteOffset").get;
        const size=readOwn(dv,"byteLength").get;
        const constructors={__proto__:null,Int8Array,Uint8Array,Uint8ClampedArray,Int16Array,
            Uint16Array,Int32Array,Uint32Array,Float16Array,Float32Array,Float64Array,
            BigInt64Array,BigUint64Array};
        function refuse() {
            throw new Failure("Value cannot be cloned","DataCloneError");
        }
        function clone(value,moves=undefined) {
            const seen=new Table(), stack=nullArray([],null);
            let work=0;
            function charge() {
                if(++work>65536) refuse();
            }
            function buffer(getter,x) {
                const source=apply(getter,x,[]);
                // A getter may detach an already copied backing store.
                if(native("dataKind",source)!=="buffer") refuse();
                return take(source);
            }
            function take(x) {
                charge();
                if(typeof x==="function" || typeof x==="symbol") refuse();
                if(x===null || typeof x!=="object") return x;
                const known=apply(get,seen,[x]);
                if(known!==undefined) return known;
                const kind=native("dataKind",x);
                let out;
                if(kind==="date") out=new date(apply(time,x,[]));
                else if(kind==="buffer") {
                    const src=new bytes(x);
                    out=(new bytes(apply(length,src,[])));
                    if(!moves || !apply(get,moves.selected,[x])) apply(copy,out,[src]);
                    out=apply(backing,out,[]);
                } else if(kind==="view") {
                    out=new view(buffer(data,x),apply(start,x,[]),apply(size,x,[]));
                } else if(kind==="typed") {
                    const ctor=constructors[apply(tag,x,[])];
                    if(!ctor) refuse();
                    out=new ctor(buffer(backing,x),apply(offset,x,[]),apply(length,x,[]));
                } else {
                    let list;
                    if(kind==="map" || kind==="set") {
                        out=kind==="map"?new Table():new KeySet();
                        list=nullArray([],null);
                        apply(kind==="map"?each:forKeys,x,[(v,k)=>{
                            charge();
                            list[list.length]=k;
                            if(kind==="map") list[list.length]=v;
                        }]);
                    } else {
                        if(kind==="array") {
                            out=[];
                            out.length=x.length;
                        } else if(kind==="record" && dataRecord(x) &&
                                  (prototype(x)===plain || prototype(x)===null)) out={};
                        else refuse();
                        list=keys(x);
                    }
                    stack[stack.length]={__proto__:null,kind,x,out,list,i:0,key:null};
                }
                apply(put,seen,[x,out]);
                return out;
            }
            const result=take(value);
            while(stack.length) {
                const f=stack[stack.length-1];
                if(f.i===f.list.length) {stack.length--;continue;}
                const k=f.list[f.i++];
                if(f.kind==="map") {
                    // Finish the key before reading the value.
                    if(f.i%2) f.key=take(k);
                    else apply(put,f.out,[f.key,take(k)]);
                } else if(f.kind==="set") apply(add,f.out,[take(k)]);
                else if(readOwn(f.x,k)) {
                    define(f.out,k,{__proto__:null,value:take(f.x[k]),enumerable:true,
                                    writable:true,configurable:true});
                }
            }
            if(moves) moves.finish(seen);
            return result;
        }
        const api={
            structuredClone(value,options=undefined) {
                if(!arguments.length) throw new BadReceiver("Expected value");
                if(options!=null && typeof options!=="object" && typeof options!=="function")
                    throw new BadReceiver("Expected clone options");
                const list=options==null?undefined:options.transfer;
                return clone(value,list===undefined?undefined:codec.transfers(list));
            }
        };
        define(window,"structuredClone",{value:api.structuredClone,enumerable:true,
                                        writable:true,configurable:true});
        return clone;
    })();

    // Share this check instead of allocating another function per handler.
    function handlerTarget(receiver,object,kind,type,subclass) {
        if(object===window) {
            receiver=receiver??window;
            if(receiver!==window) throw new BadReceiver("Illegal invocation");
        }
        const s=state(receiver);
        if(s.kind!==kind && s.kind!==subclass) throw new BadReceiver("Illegal invocation");
        if(kind===Element && (type==="load" || type==="error")) {
            const tag=native("name",s.id);
            if(tag==="BODY" || tag==="FRAMESET") return state(window);
        }
        return s;
    }
    // Keep an IDL handler in its original slot until deactivation.
    // Its listener is distinct from one added with the same callback.
    function handlerProperty(object,kind,type,subclass=undefined) {
        define(object,"on"+type,{
            __proto__:null,enumerable:true,configurable:true,
            get() {
                const map=handlerTarget(this,object,kind,type,subclass).handlers;
                return map && map[type] ? map[type].callback : null;
            },
            set(value) {
                const s=handlerTarget(this,object,kind,type,subclass), entry=s.handlers && s.handlers[type];
                if(value===null || (typeof value!=="function" && typeof value!=="object")) {
                    if(entry) {
                        remove(s,entry);
                        s.handlers[type]=null;
                    }
                } else if(entry) {
                    const changed=(typeof entry.callback==="function")!==(typeof value==="function");
                    if(changed)countUI(s,entry,-1,true);
                    entry.callback=value;
                    if(changed)countUI(s,entry,1,true);
                } else {
                    if(!s.handlers) s.handlers=create(null);
                    s.handlers[type]=appendListener(s,type,value,false,false,false,true);
                }
            }
        });
    }
    if(observe && native("hasViewport")) {
        const viewport=i=>native("viewport",i), round=Math.round, Limit=RangeError;
        for(const [name,index] of [["innerWidth",0],["innerHeight",1],["devicePixelRatio",2]])
            define(window,name,{configurable:true,enumerable:true,get(){
                if((this??window)!==window) throw new BadReceiver("Illegal invocation");
                return index===2?viewport(index):round(viewport(index));
            },set(value){
                if((this??window)!==window) throw new BadReceiver("Illegal invocation");
                define(window,name,{__proto__:null,value,writable:true,configurable:true,enumerable:true});
            }});
        const active=new KeySet(), add=KeySet.prototype.add, drop=KeySet.prototype.delete;
        const globalState=state(window), sampleGeometry=observe;
        let width=0,height=0,nextMedia=0;
        class MediaQueryList {
            constructor(){throw new BadReceiver("Illegal constructor");}
            get media(){return state(this,MediaQueryList).owner.query;}
            get matches(){return native("matchMedia",state(this,MediaQueryList).owner.query);}
            addListener(fn){
                state(this,MediaQueryList);
                listen(this,"change",fn,false,true);
            }
            removeListener(fn){
                state(this,MediaQueryList);
                listen(this,"change",fn,false,false);
            }
        }
        class MediaQueryListEvent {
            constructor(type,init=undefined) {
                initEvent(this,arguments,false);
                const media=init?.media;
                constant(this,"media",media===undefined?"":string(media));
                constant(this,"matches",!!init?.matches);
            }
        }
        setPrototype(MediaQueryList.prototype,EventTarget.prototype);
        setPrototype(MediaQueryList,EventTarget);
        setPrototype(MediaQueryListEvent.prototype,Event.prototype);
        setPrototype(MediaQueryListEvent,Event);
        handlerProperty(MediaQueryList.prototype,MediaQueryList,"change");
        handlerProperty(window,EventTarget,"resize");
        for(const type of [MediaQueryList,MediaQueryListEvent])
            define(window,type.name,{value:type,configurable:true,writable:true});
        window.matchMedia={matchMedia(value){
            if(!arguments.length) throw new BadReceiver("Expected a media query");
            const query=string(value), list=create(MediaQueryList.prototype);
            const last=native("matchMedia",query);
            register(list,null,MediaQueryList,false,{__proto__:null,list,query,last,count:0,index:nextMedia++});
            return list;
        }}.matchMedia;
        // Keep a strong root only while change listeners are attached.
        interest=(s,type,on)=>{
            if(s===globalState && type==="resize") {
                if(on && !resizeCount) {width=viewport(0);height=viewport(1);}
                resizeCount+=on?1:-1;
            } else if(s.kind===MediaQueryList && type==="change") {
                const q=s.owner;
                if(on) {
                    if(!q.count) {
                        if(mediaCount>=64) throw new Limit("Too many observed media queries");
                        q.last=native("matchMedia",q.query);
                        apply(add,active,[q]);
                        mediaCount++;
                    }
                    q.count++;
                } else if(!--q.count) {
                    apply(drop,active,[q]);
                    mediaCount--;
                }
            } else return;
            watch(geometryCount);
        };
        observe=()=>{
            const batch=nullArray([],null);
            apply(forKeys,active,[q=>{
                const result=native("matchMedia",q.query);
                if(result!==q.last) {
                    q.last=result;
                    batch[batch.length]={__proto__:null,list:q.list,media:q.query,matches:result,index:q.index};
                }
            }]);
            if(resizeCount && (width!==viewport(0) || height!==viewport(1))) {
                width=viewport(0);height=viewport(1);
                dispatch(window,new Event("resize"),true);
            }
            if(batch.length>1) apply(sortObservers,batch,[(a,b)=>a.index-b.index]);
            for(let i=0;i<batch.length;i++){
                const item=batch[i];
                dispatch(item.list,new MediaQueryListEvent("change",item),true);
            }
            sampleGeometry();
        };
    }
    for(const kind of [...uiTypes,"input","change","load","error","submit","invalid","toggle"]) {
        handlerProperty(window,EventTarget,kind);
        handlerProperty(Document.prototype,Document,kind);
        handlerProperty(Element.prototype,Element,kind);
    }
    handlerProperty(Document.prototype,Document,"readystatechange");

    let moveHistory;
    if(native("hasHistory")) {
        const entries=nullArray([null],null), locate=String.prototype.indexOf;
        let at=0, current=null;
        function checkHistory(receiver) {
            if(receiver!==history) throw new BadReceiver("Illegal invocation");
        }
        function remember(push,value) {
            if(push) {
                entries.length=at+1;
                if(entries.length===64) {
                    for(let i=1;i<64;i++) entries[i-1]=entries[i];
                } else at++;
            }
            entries[at]=value;
            current=cloneData(value);
        }
        function write(receiver,args,push) {
            checkHistory(receiver);
            if(args.length<2) throw new BadReceiver("Expected state and title");
            string(args[1]);
            const url=args.length>2 && args[2]!=null?string(args[2]):"";
            const saved=cloneData(args[0]);
            const next=!addressFits(url)?null:url===""?native("documentURL"):native("url","request",url,native("baseURI"));
            if(next===null || !native("history",push?"push":"replace",next)) {
                throw new Failure("Invalid history URL","SecurityError");
            }
            remember(push,saved);
        }
        class History {
            constructor(){throw new BadReceiver("Illegal constructor");}
            get length(){checkHistory(this);return native("history","length");}
            get state(){checkHistory(this);return current;}
            pushState(data,title){write(this,arguments,true);}
            replaceState(data,title){write(this,arguments,false);}
            go(delta=0){checkHistory(this);native("history","go",delta|0);}
            back(){checkHistory(this);native("history","go",-1);}
            forward(){checkHistory(this);native("history","go",1);}
        }
        for(const name of ["length","state","pushState","replaceState","go","back","forward"])
            define(History.prototype,name,{enumerable:true});
        const history=create(History.prototype);
        define(History.prototype,Symbol.toStringTag,{value:"History",configurable:true});
        define(window,"History",{value:History,configurable:true,writable:true});
        define(window,"history",{enumerable:true,configurable:true,get(){
            if(this!==window) throw new BadReceiver("Illegal invocation");
            return history;
        }});
        handlerProperty(window,EventTarget,"popstate");
        handlerProperty(window,EventTarget,"hashchange");
        function hash(url) {
            const pos=apply(locate,url,["#"]);
            return pos<0?null:apply(slice,url,[pos]);
        }
        moveHistory=(type,oldURL)=>{
            const next=native("documentURL");
            if(type==="fragment" || type==="replaceFragment") remember(type==="fragment",null);
            else {
                at=native("history","index");
                current=cloneData(entries[at]);
                const event=new Event("popstate");
                constant(event,"state",current);
                dispatch(window,event,true);
            }
            if(hash(oldURL)!==hash(next)) {
                const event=new Event("hashchange");
                constant(event,"oldURL",oldURL);
                constant(event,"newURL",next);
                dispatch(window,event,true);
            }
            return false;
        };
    }

    function dispatch(target,event,trusted,override=target,failed=undefined) {
        const t=state(target);
        if(t.kind===TokenList) throw new BadReceiver("Expected an event target");
        const e=eventState(event);
        if(e.path) {
            throw new Failure("Event already being dispatched","InvalidStateError");
        }
        // Capture the path before any listener runs. Detached subtrees
        // and standalone targets never propagate to the window.
        const path=create(null), targets=create(null), boundaries=create(null);
        path[0]=target;
        targets[0]=override;
        let length=1, id=t.id, adjusted=override;
        while(id!==null) {
            const parent=native("parent",id);
            if(parent===null) {
                const host=e.composed && shadowHost(id);
                if(!host) break;
                adjusted=host;
                boundaries[length]=true;
                id=receiver(host);
            } else id=parent;
            targets[length]=adjusted;
            path[length++]=wrap(id);
        }
        if(path[length-1]===document && e.type!=="load") {
            targets[length]=adjusted;
            path[length++]=window;
        }
        path.length=length;
        function invoke(index,capture) {
            const current=path[index];
            e.current=current;
            e.target=targets[index];
            e.phase=index===0 || boundaries[index]?2:capture?1:3;
            const s=state(current);
            // Snapshot this invocation, but notice removal during a listener.
            const list=create(null);
            let n=0;
            for(let p=s.head;p;p=p.next)
                if(p.type===e.type && p.capture===capture) list[n++]=p;
            for(let i=0;i<n&&!e.immediate;i++) {
                const p=list[i];
                if(p.removed) continue;
                if(p.once) remove(s,p);
                e.passive=p.passive;
                try {
                    const f=p.callback;
                    if(p.handler) {
                        if(typeof f==="function") {
                            const d=e.report;
                            if(current===window && e.type==="error" && d) {
                                if(apply(f,current,[d.message,d.filename,d.lineno,d.colno,d.error])===true && e.cancelable)
                                    e.cancelled=true;
                            } else if(apply(f,current,[event])===false && e.cancelable) e.cancelled=true;
                        }
                    } else if(typeof f==="function") apply(f,current,[event]);
                    else apply(f.handleEvent,f,[event]);
                } catch(error) {
                    if(failed) failed();
                    native("error");
                }
                e.passive=false;
            }
        }
        e.path=path;
        e.target=override;
        e.trusted=trusted;
        try {
            for(let i=length-1;i>=0&&!e.stop;i--) invoke(i,true);
            for(let i=0;i<length&&!e.stop;i++) if(!i || e.bubbles || boundaries[i]) invoke(i,false);
        } finally {
            e.target=adjusted;
            e.current=null;
            e.phase=0;
            e.path=null;
            e.stop=e.immediate=e.passive=false;
        }
        return e.cancelled;
    }

    const post=(handler,delay=0)=>{
        const job={handler,args:[],id:0,level:0,repeat:false,
                   due:native("timerNow")+delay,order:++order,index:-1};
        repair(heap.length,job);
        return job;
    };
    if(indexed) {
        indexed(native,codec,dataRecord,post,fn=>apply(then,tick,[fn]),EventTarget,Event,register,handlerProperty,dispatch,constant);
    }
    let workerReply;
    if(codec && native("hasWorkers")) {
        const ids=new WeakMap(), targets=new Table();
        function workerId(object) {
            const id=apply(weakGet,ids,[object]);
            if(id===undefined) throw new BadReceiver("Illegal invocation");
            return id;
        }
        class Worker {
            constructor(url,options=undefined) {
                if(!arguments.length)
                    throw new BadReceiver("Expected a worker URL");
                const specifier=string(url);
                if(options!=null && typeof options!=="object" && typeof options!=="function")
                    throw new BadReceiver("Expected worker options");
                const mode=options==null?undefined:options.type;
                if(mode!==undefined && string(mode)!=="classic")
                    throw new BadReceiver("Unsupported worker type");
                const address=!addressFits(specifier)?null:native("url","request",specifier,native("baseURI"));
                const id=address===null?null:native("worker","start",address);
                if(id===null) {
                    throw new Failure("Worker not admitted","SecurityError");
                }
                register(this,null,Worker);
                apply(weakSet,ids,[this,id]);
                apply(put,targets,[id,this]);
            }
            postMessage(value,transfer=undefined) {
                const id=workerId(this);
                if(!arguments.length) throw new BadReceiver("Expected a message");
                codec.post(value,transfer,dataRecord,wire=>native("worker","post",id,wire));
            }
            terminate() {
                const id=workerId(this);
                native("worker","terminate",id);
                apply(erase,targets,[id]);
            }
        }
        setPrototype(Worker.prototype,EventTarget.prototype);
        setPrototype(Worker,EventTarget);
        handlerProperty(Worker.prototype,Worker,"message");
        handlerProperty(Worker.prototype,Worker,"error");
        define(window,"Worker",{value:Worker,writable:true,configurable:true});
        workerReply=(id,wire)=>{
            if(wire===1) {apply(erase,targets,[id]);return false;}
            const target=apply(get,targets,[id]);
            const message=typeof wire==="string";
            const event=new Event(message?"message":"error");
            if(message) constant(event,"data",codec.decode(wire,true));
            else apply(erase,targets,[id]);
            return dispatch(target,event,true);
        };
    }
    const eventAPI={
        __proto__:null,EventTarget,register,handlerProperty,constant,post,unlink,
        emit(target,type){dispatch(target,new Event(type),true);},
        Event,dispatch
    };
    const blobs=installBlobs(native,eventAPI);
    forms=installForms(native,root,wrap,receiver,inputId,contains,constant,
        Event,initEvent,dispatch,HTMLElement,HTMLInputElement,blobs.lookup,edit,id=>{
            const parent=native("parent",id);
            if(parent!==null)return parent;
            const host=shadowHost(id);
            return host?receiver(host):null;
        });
    const reply=installFetch && installFetch(eventAPI,installSocket,blobs,forms.collect);
    return (type,id,payload,code,flags,signature,pageX,pageY,button,buttons,deltaX,deltaY)=>{
        if(type==="passkey")return forms.finish(id,payload,code,flags,signature);
        if(typeof type==="number") return reply.fetch(type,id,payload,code,flags,signature);
        if(type==="socket") return reply.socket(id,payload,code,flags);
        if(type==="worker") return workerReply(id,payload);
        if(type==="fragment" || type==="replaceFragment" || type==="traverse") return moveHistory(type,id);
        if(type==="timer") return fireTimer();
        if(type==="observe") return observe();
        if(type==="disclose"){
            edit("toggleAttribute",id,"open",-1);
            return dispatch(wrap(id),new Event("toggle",{__proto__:null}),true);
        }
        if(type==="sweep") return collect();
        if(type==="readystatechange") {
            readyState="complete";
            return dispatch(document,new Event(type),true);
        }
        if(type==="windowLoad") return dispatch(window,new Event("load"),true,document);
        // Form activation still runs without a listener for the click.
        if(type==="click" && !uiCounts.click)return forms.click(id,null,payload);
        const event=uiBits[type]
            ?hostUI(type,payload,code,flags,signature,pageX,pageY,button,buttons,deltaX,deltaY,id)
            :new Event(type,{__proto__:null,bubbles:type!=="error" && type!=="load",composed:type==="input"});
        if(type==="input") constant(event,"data",typeof payload==="string"?payload:null);
        if(type==="click")return forms.click(id,event,payload);
        return dispatch(wrap(id),event,true);
    };
})
