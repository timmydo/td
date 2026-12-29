// Installed before page code, only when the host supplies layout.
((native,receiver,Rect,constant,watch)=>{
    "use strict";
    const apply=Reflect.apply, define=Object.defineProperty, create=Object.create,
        proto=Array.prototype, setPrototype=Object.setPrototypeOf, freeze=Object.freeze,
        read=WeakMap.prototype.get, write=WeakMap.prototype.set, Table=Map,
        put=Map.prototype.set, get=Map.prototype.get, remove=Map.prototype.delete,
        each=Map.prototype.forEach, clear=Map.prototype.clear, sort=Array.prototype.sort,
        Bad=TypeError, Limit=RangeError, Invalid=DOMException, max=Math.max, min=Math.min,
        finite=Number.isFinite, slice=String.prototype.slice, string=String,round=Math.round,
        states=new WeakMap(), active=new Table();
    let targets=0;
    function list(){return setPrototype([],null);}
    function state(self,intersection){
        const s=apply(read,states,[self]);
        if(!s || s.intersection!==intersection) throw new Bad("Illegal invocation");
        return s;
    }
    function install(self,callback,intersection){
        if(typeof callback!=="function") throw new Bad("Expected a callback");
        const s={self,callback,intersection,items:new Table(),count:0,entries:list(),
            limits:null,margin:null,css:null};
        apply(write,states,[self,s]);
        return s;
    }
    function add(s,target,box){
        const id=receiver(target), prior=apply(get,s.items,[target]);
        if(prior && prior.box===box) return;
        if(!prior){
            if(targets>=256) throw new Limit("Too many observed targets");
            targets++;
            if(!s.count++) apply(put,active,[s,s]);
        }
        apply(put,s.items,[target,{id,target,box,width:0,height:0,index:-1,hit:false,sample:null}]);
        watch(targets);
    }
    function drop(s,target){
        receiver(target);
        if(apply(remove,s.items,[target])){
            if(!--s.count) apply(remove,active,[s]);
            watch(--targets);
        }
    }
    function disconnect(s){
        if(!s.count) return;
        targets-=s.count;
        s.count=0;
        apply(clear,s.items,[]);
        apply(remove,active,[s]);
        watch(targets);
    }
    function take(s){
        const entries=s.entries;
        s.entries=list();
        return setPrototype(entries,proto);
    }
    class ResizeObserver {
        constructor(callback){install(this,callback,false);}
        observe(target,options){
            const s=state(this,false), value=options?.box;
            const box=value===undefined ? "content-box" : string(value);
            if(box!=="content-box" && box!=="border-box") throw new Bad("Unsupported box");
            add(s,target,box);
        }
        unobserve(target){drop(state(this,false),target);}
        disconnect(){disconnect(state(this,false));}
    }
    class ResizeObserverEntry {constructor(){throw new Bad("Illegal constructor");}}
    class ResizeObserverSize {constructor(){throw new Bad("Illegal constructor");}}
    function size(width,height){
        const item=create(ResizeObserverSize.prototype);
        constant(item,"inlineSize",width);
        constant(item,"blockSize",height);
        return freeze([item]);
    }
    const field=i=>native("geometryField",i);
    function resize(item){
        native("geometry",item.id);
        const w=field(2),h=field(3),cx=field(6),cy=field(7),cw=field(8),ch=field(9);
        const border=item.box==="border-box",width=border?w:cw,height=border?h:ch;
        if(item.width===width && item.height===height) return;
        item.width=width;item.height=height;
        const entry=create(ResizeObserverEntry.prototype);
        constant(entry,"target",item.target);
        constant(entry,"contentRect",new Rect(cx,cy,cw,ch));
        constant(entry,"borderBoxSize",size(w,h));
        constant(entry,"contentBoxSize",size(cw,ch));
        return entry;
    }
    function margin(s,input){
        const text=input===undefined?"0px":string(input), sides=list();
        if(text.length>256) throw new Invalid("Invalid root margin","SyntaxError");
        let i=0;
        while(i<text.length){
            if(text[i]<=" "){i++;continue;}
            const start=i;
            if(text[i]==="-" || text[i]==="+") i++;
            let dot=false;
            while(i<text.length){
                const c=text[i];
                if(c==="." && !dot) dot=true;
                else if(c<"0" || c>"9") break;
                i++;
            }
            const value=+apply(slice,text,[start,i]);
            if(start===i || !finite(value)) throw new Invalid("Invalid root margin","SyntaxError");
            const percent=text[i]==="%";
            if(percent) i++;
            else if(text[i]==="p" && text[i+1]==="x") i+=2;
            else throw new Invalid("Expected px or %","SyntaxError");
            if((i<text.length && text[i]>" ") || sides.length===4)
                throw new Invalid("Invalid root margin","SyntaxError");
            sides[sides.length]={value,percent};
        }
        if(!sides.length) throw new Invalid("Invalid root margin","SyntaxError");
        if(sides.length===1) sides[1]=sides[0];
        if(sides.length===2) sides[2]=sides[0];
        if(sides.length===3) sides[3]=sides[1];
        s.margin=sides;
        s.css="";
        for(let j=0;j<4;j++){
            const side=sides[j];
            s.css+=(j?" ":"")+side.value+(side.percent?"%":"px");
        }
    }
    class IntersectionObserver {
        constructor(callback,options){
            const s=install(this,callback,true);
            if(options?.root!=null) throw new Bad("Expected viewport root");
            margin(s,options?.rootMargin);
            const levels=options?.threshold, limits=list();
            function level(x){
                const value=+x;
                if(!(value>=0 && value<=1) || limits.length>=64) throw new Limit("Invalid threshold");
                limits[limits.length]=value;
            }
            if(levels!=null && (typeof levels==="object" || typeof levels==="function")){
                for(const value of levels) level(value);
            } else if(levels!==undefined) level(levels);
            if(!limits.length) level(0);
            apply(sort,limits,[(a,b)=>a-b]);
            s.limits=freeze(setPrototype(limits,proto));
        }
        get root(){state(this,true);return null;}
        get rootMargin(){return state(this,true).css;}
        get thresholds(){return state(this,true).limits;}
        observe(target){add(state(this,true),target,null);}
        unobserve(target){drop(state(this,true),target);}
        disconnect(){disconnect(state(this,true));}
        takeRecords(){return take(state(this,true));}
    }
    class IntersectionObserverEntry {constructor(){throw new Bad("Illegal constructor");}}
    function intersection(s,item,time){
        const x=native("geometry",item.id),y=field(1),w=field(2),h=field(3);
        const vw=field(10),vh=field(11);
        function side(i){
            const m=s.margin[i];
            return m.percent?m.value*vw/100:m.value;
        }
        const top=-side(0),right=vw+side(1),bottom=vh+side(2),left=-side(3);
        // Quantize lengths, never positions. Keep the last sample at
        // sub-grid ties so translation noise cannot flip a threshold.
        const l=max(left,field(13)),t=max(top,field(14)),visible=field(12);
        const dx=min(right,field(15))-l,dy=min(bottom,field(16))-t,last=item.sample;
        function same(a,b){return a-b<.00001 && b-a<.00001;}
        if(last && last.visible===visible && same(w,last.w) && same(h,last.h) &&
            same(dx,last.dx) && same(dy,last.dy))return;
        item.sample={visible,w,h,dx,dy};
        const iw=round(dx*1000),ih=round(dy*1000);
        const hit=visible && iw>=0 && ih>=0;
        const area=round(w*1000)*round(h*1000);
        const ratio=!hit?0:area===0?1:min(1,iw*ih/area);
        let index=0;
        while(index<s.limits.length && s.limits[index]<=ratio) index++;
        if(index===item.index && hit===item.hit) return;
        item.index=index;item.hit=hit;
        const entry=create(IntersectionObserverEntry.prototype);
        constant(entry,"target",item.target);
        constant(entry,"time",time);
        constant(entry,"rootBounds",new Rect(left,top,max(0,right-left),max(0,bottom-top)));
        constant(entry,"boundingClientRect",new Rect(x,y,w,h));
        constant(entry,"intersectionRect",hit?new Rect(l,t,iw/1000,ih/1000):new Rect());
        constant(entry,"isIntersecting",hit);
        constant(entry,"intersectionRatio",ratio);
        return entry;
    }
    for(const type of [ResizeObserver,ResizeObserverEntry,ResizeObserverSize,
        IntersectionObserver,IntersectionObserverEntry]){
        define(globalThis,type.name,{value:type,writable:true,configurable:true});
    }
    return ()=>{
        const batch=list(),time=native("timerNow");
        // Gather against one version before invoking any author callback.
        apply(each,active,[s=>{
            apply(each,s.items,[item=>{
                const entry=s.intersection?intersection(s,item,time):resize(item);
                if(entry) s.entries[s.entries.length]=entry;
            }]);
            if(s.entries.length) batch[batch.length]=s;
        }]);
        for(let i=0;i<batch.length;i++){
            const s=batch[i];
            if(!s.entries.length) continue;
            try{apply(s.callback,s.self,[take(s),s.self]);}
            catch(e){native("error");}
        }
    };
})
