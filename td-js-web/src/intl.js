// UTC and built-in labels for page and worker realms.
(()=>{
    "use strict";
    const apply=Reflect.apply, define=Object.defineProperty, create=Object.create, object=Object;
    const Bad=TypeError, Invalid=RangeError, string=String, floor=Math.floor, min=Math.min, max=Math.max;
    const Weak=WeakMap, get=Weak.prototype.get, put=Weak.prototype.set;
    const lower=String.prototype.toLowerCase, upper=String.prototype.toUpperCase;
    const slice=String.prototype.slice, index=String.prototype.indexOf, repeat=String.prototype.repeat;
    const exec=RegExp.prototype.exec, join=Array.prototype.join;
    const part=(v,i,j)=>apply(slice,v,[i,j]), zeros=n=>apply(repeat,"0",[n]);
    const tag=Symbol.toStringTag;
    function property(o,k,v) {
        define(o,k,{__proto__:null,value:v,configurable:true,writable:true});
    }
    function add(list,value) {
        define(list,list.length,{__proto__:null,value,configurable:true,writable:true,enumerable:true});
    }
    function text(v) {
        if(typeof v==="symbol") throw new Bad("Expected a string");
        return string(v);
    }
    function options(v) {
        if(v===null) throw new Bad("Expected options");
        return v===undefined ? create(null) : v;
    }
    function choice(v,allowed,other) {
        if(v===undefined) return other;
        const s=text(v);
        for(let i=0;i<allowed.length;i++) if(s===allowed[i]) return s;
        throw new Invalid("Invalid format option");
    }
    function digits(v,least,most,other) {
        if(v===undefined) return other;
        const n=+v;
        if(!(n>=least && n<=most)) throw new Invalid("Digit count out of range");
        return floor(n);
    }
    function locales(input,calendar=false) {
        const out=[];
        if(input===undefined) return out;
        if(input===null) throw new Bad("Expected locales");
        const single=typeof input==="string";
        const list=single ? [input] : object(input);
        const length=floor(+list.length);
        if(length>256) throw new Invalid("Locale list limit");
        for(let i=0;i<length;i++) {
            if(!(i in list)) continue;
            const item=list[i];
            if(item===null || (typeof item!=="string" && typeof item!=="object" && typeof item!=="function"))
                throw new Bad("Expected a language tag");
            const s=text(item);
            if(s.length>255 || !apply(exec,/^[A-Za-z]{2,3}(-[A-Za-z0-9]{1,8})*$|^[A-Za-z]{5,8}(-[A-Za-z0-9]{1,8})*$/,[s]))
                throw new Invalid("Invalid language tag");
            const name=apply(lower,s,[]);
            let canonical=part(name,0,2);
            if(name.length>2 && name[2]!=="-")continue;
            if(canonical!=="en" && !(calendar && canonical==="es"))continue;
            for(let a=3;a<s.length;) {
                let end=apply(index,s,["-",a]);
                if(end===-1) end=s.length;
                let word=part(name,a,end);
                if(word.length===2) word=apply(upper,word,[]);
                else if(word.length===4) word=apply(upper,word[0],[])+part(word,1);
                canonical+="-"+word;
                a=end+1;
            }
            let known=false;
            for(let j=0;j<out.length;j++) if(out[j]===canonical)known=true;
            if(!known)add(out,canonical);
        }
        return out;
    }

    function writer(parts) {
        const items=[];
        return {
            __proto__:null,
            emit(type,value){add(items,parts ? {type,value} : value);},
            finish(){return parts ? items : apply(join,items,[""]);}
        };
    }
    function formatter(ctor,name,table,format) {
        const proto=ctor.prototype;
        function state(obj) {
            const state=apply(get,table,[obj]);
            if(!state) throw new Bad("Incompatible formatter");
            return state;
        }
        property(ctor,"supportedLocalesOf",function supportedLocalesOf(input,config=undefined) {
            const out=locales(input,ctor===DateTimeFormat);
            choice(options(config).localeMatcher,["lookup","best fit"]);
            return out;
        });
        define(ctor,"prototype",{__proto__:null,writable:false});
        define(proto,tag,{__proto__:null,configurable:true,value:"Intl."+name});
        define(proto,"format",{__proto__:null,configurable:true,get(){
            const rec=state(this);
            if(!rec.bound) rec.bound=value=>format(rec,value,false);
            return rec.bound;
        }});
        property(proto,"formatToParts",function formatToParts(value){return format(state(this),value,true);});
        property(proto,"resolvedOptions",function resolvedOptions(){return {...state(this).settings};});
        property(intl,name,ctor);
    }
    const intl={};
    define(intl,tag,{__proto__:null,value:"Intl",configurable:true});

    const numbers=new Weak();
    const symbols={__proto__:null,USD:"$",EUR:"€",GBP:"£",JPY:"¥",CAD:"CA$",AUD:"A$",INR:"₹",CNY:"CN¥"};
    function NumberFormat(requested=undefined,config=undefined) {
        if(!new.target) return new NumberFormat(requested,config);
        locales(requested);
        const o=options(config);
        choice(o.localeMatcher,["lookup","best fit"]);
        const style=choice(o.style,["decimal","percent","currency"],"decimal");
        const s={__proto__:null,locale:"en-US",numberingSystem:"latn",style};
        const currency=o.currency;
        if(currency!==undefined) {
            const code=text(currency);
            if(!apply(exec,/^[A-Za-z]{3}$/,[code])) throw new Invalid("Invalid currency");
            if(style==="currency")s.currency=apply(upper,code,[]);
        } else if(style==="currency") throw new Bad("Currency is required");
        const display=choice(o.currencyDisplay,["symbol","narrowSymbol","code"],"symbol");
        const sign=choice(o.currencySign,["standard","accounting"],"standard");
        if(style==="currency"){s.currencyDisplay=display;s.currencySign=sign;}
        s.notation=choice(o.notation,["standard","compact"],"standard");
        s.minimumIntegerDigits=digits(o.minimumIntegerDigits,1,21,1);
        const lo=o.minimumFractionDigits, hi=o.maximumFractionDigits;
        const ls=o.minimumSignificantDigits, hs=o.maximumSignificantDigits;
        const compactDefault=s.notation==="compact" && lo===undefined && hi===undefined && ls===undefined && hs===undefined;
        s.roundingPriority=compactDefault?"morePrecision":"auto";
        if(compactDefault) {
            s.minimumFractionDigits=s.maximumFractionDigits=0;
            s.minimumSignificantDigits=1;
            s.maximumSignificantDigits=2;
        } else if(ls!==undefined || hs!==undefined) {
            s.minimumSignificantDigits=digits(ls,1,21,1);
            s.maximumSignificantDigits=digits(hs,s.minimumSignificantDigits,21,21);
        } else {
            const standardCurrency=style==="currency" && s.notation==="standard";
            const places=standardCurrency && s.currency!=="JPY" && s.currency!=="KRW" ? 2 : 0;
            const defaults=standardCurrency || style==="percent" ? places : 3;
            const least=digits(lo,0,100), most=digits(hi,0,100);
            s.minimumFractionDigits=least ?? min(places,most??places);
            s.maximumFractionDigits=most ?? max(defaults,s.minimumFractionDigits);
            if(s.minimumFractionDigits>s.maximumFractionDigits) throw new Invalid("Inconsistent fraction limits");
        }
        if(s.notation==="compact")s.compactDisplay=choice(o.compactDisplay,["short","long"],"short");
        const group=o.useGrouping, preferred=s.notation==="compact" ? "min2" : "auto";
        s.useGrouping=group===true?"always":group!==undefined && !group ? false :
            group==="true" || group==="false" ? preferred : choice(group,["auto","always","min2"],preferred);
        s.signDisplay=choice(o.signDisplay,["auto","always","never","exceptZero","negative"],"auto");
        apply(put,numbers,[this,{__proto__:null,settings:s,bound:undefined,compactDefault}]);
    }
    // Round the shortest decimal spelling, before padding or grouping.
    function rounded(raw,point,keep) {
        if(keep<0) return {__proto__:null,raw:"0",point:1};
        if(keep>=raw.length) return {__proto__:null,raw,point};
        if(raw[keep]<"5") raw=part(raw,0,keep);
        else {
            let i=keep-1;
            while(i>=0 && raw[i]==="9")i--;
            if(i<0) {raw="1"; point++;}
            else raw=part(raw,0,i)+string(+raw[i]+1);
        }
        return {__proto__:null,raw:raw||"0",point:raw?point:1};
    }
    const compactShort=["","K","M","B","T"], compactLong=["","thousand","million","billion","trillion"];
    function decimal(raw,s,compactDefault) {
        let power=apply(index,raw,["e"]);
        const exponent=power<0?0:+part(raw,power+1);
        if(power>=0)raw=part(raw,0,power);
        let point=apply(index,raw,["."]);
        if(point<0)point=raw.length;
        else raw=part(raw,0,point)+part(raw,point+1);
        point+=exponent+(s.style==="percent"?2:0);
        let start=0;
        while(start<raw.length && raw[start]==="0")start++;
        if(start===raw.length) {raw="0";point=1;}
        else {raw=part(raw,start);point-=start;}
        let unit=s.notation==="compact"?max(0,min(4,floor((point-1)/3))):0;
        point-=3*unit;
        const keep=compactDefault ? max(point,2) : s.maximumSignificantDigits ?? point+s.maximumFractionDigits;
        const r=rounded(raw,point,keep);
        point=r.point;
        raw=r.raw;
        if(point>3 && unit<4 && s.notation==="compact"){unit++;point-=3;}
        const needed=s.minimumSignificantDigits!==undefined ? max(0,s.minimumSignificantDigits-point) : s.minimumFractionDigits;
        let integer=point<=0?"0":part(raw,0,point)+zeros(max(0,point-raw.length));
        let fraction=point<=0?zeros(-point)+raw:part(raw,point);
        let end=fraction.length;
        while(end>needed && fraction[end-1]==="0")end--;
        fraction=part(fraction,0,end)+zeros(max(0,needed-end));
        integer=zeros(max(0,s.minimumIntegerDigits-integer.length))+integer;
        return {__proto__:null,integer,fraction,unit,zero:raw==="0"};
    }
    function number(rec,value,parts) {
        const n=typeof value==="bigint"?value:+value;
        const negative=n<0 || (n===0 && 1/n<0);
        const raw=string(negative?-n:n), s=rec.settings;
        const data=raw==="NaN" || raw==="Infinity" ? undefined : decimal(raw,s,rec.compactDefault);
        const zero=raw==="NaN" || data?.zero;
        const sig=s.signDisplay, minus=negative && sig!=="never" && (!zero || sig==="always" || sig==="auto");
        const accounting=minus && s.currencySign==="accounting";
        const w=writer(parts), emit=w.emit;
        if(accounting)emit("literal","(");
        else if(minus) emit("minusSign","-");
        else if(sig==="always" || (sig==="exceptZero" && !zero))emit("plusSign","+");
        if(s.style==="currency") {
            const symbol=s.currencyDisplay==="code"?undefined:symbols[s.currency];
            emit("currency",symbol??s.currency);
            if(!symbol)emit("literal","\u00a0");
        }
        if(!data) {
            if(raw==="NaN") emit("nan","NaN");
            else emit("infinity","∞");
        } else {
            const whole=data.integer;
            if(s.useGrouping && whole.length>=(s.useGrouping==="min2"?5:4)) {
                let at=whole.length%3 || 3;
                emit("integer",part(whole,0,at));
                for(;at<whole.length;at+=3){
                    emit("group",",");
                    emit("integer",part(whole,at,at+3));
                }
            } else emit("integer",whole);
            if(data.fraction){emit("decimal",".");emit("fraction",data.fraction);}
            if(data.unit) {
                if(s.compactDisplay==="long"){emit("literal"," ");emit("compact",compactLong[data.unit]);}
                else emit("compact",compactShort[data.unit]);
            }
        }
        if(s.style==="percent")emit("percentSign","%");
        if(accounting)emit("literal",")");
        return w.finish();
    }
    formatter(NumberFormat,"NumberFormat",numbers,number);

    const dates=new Weak(), Time=Date, now=Time.now;
    const date=Time.prototype, yearOf=date.getUTCFullYear, monthOf=date.getUTCMonth;
    const dayOf=date.getUTCDate, weekdayOf=date.getUTCDay, hourOf=date.getUTCHours;
    const minuteOf=date.getUTCMinutes, secondOf=date.getUTCSeconds, msOf=date.getUTCMilliseconds;
    const months=["January","February","March","April","May","June","July","August","September","October","November","December"];
    const weekdays=["Sunday","Monday","Tuesday","Wednesday","Thursday","Friday","Saturday"];
    const monthsES=["enero","febrero","marzo","abril","mayo","junio","julio","agosto","septiembre","octubre","noviembre","diciembre"];
    const weekdaysES=["domingo","lunes","martes","miércoles","jueves","viernes","sábado"];
    function calendarLocale(requested) {
        const list=locales(requested,true);
        if(!list.length || part(list[0],0,2)!=="es")return "en-US";
        return list[0]==="es-ES" || part(list[0],0,6)==="es-ES-"?"es-ES":"es";
    }
    const widths=["long","short","narrow"], numeric=["numeric","2-digit"], styles=["full","long","medium","short"];
    function DateTimeFormat(requested=undefined,config=undefined) {
        if(!new.target) return new DateTimeFormat(requested,config);
        const locale=calendarLocale(requested), spanish=locale!=="en-US";
        const o=options(config);
        choice(o.localeMatcher,["lookup","best fit"]);
        const s={__proto__:null,locale,calendar:"gregory",numberingSystem:"latn",timeZone:"UTC"};
        const h12=o.hour12, selected=choice(o.hourCycle,["h11","h12","h23","h24"],spanish?"h23":"h12");
        const cycle=h12===undefined ? selected : h12?"h12":"h23";
        const zone=o.timeZone;
        if(zone!==undefined) {
            const z=apply(lower,text(zone),[]);
            if(z!=="utc" && z!=="etc/utc" && z!=="gmt" && z!=="etc/gmt")
                throw new Invalid("Invalid time zone");
        }
        const f={__proto__:null,
            weekday:choice(o.weekday,widths),era:choice(o.era,widths),
            year:choice(o.year,numeric),month:choice(o.month,["numeric","2-digit","long","short","narrow"]),
            day:choice(o.day,numeric),dayPeriod:choice(o.dayPeriod,widths),
            hour:choice(o.hour,numeric),minute:choice(o.minute,numeric),second:choice(o.second,numeric),
            fractionalSecondDigits:digits(o.fractionalSecondDigits,1,3),
            timeZoneName:choice(o.timeZoneName,["short","long","shortOffset","longOffset","shortGeneric","longGeneric"])
        };
        choice(o.formatMatcher,["basic","best fit"]);
        const ds=choice(o.dateStyle,styles), ts=choice(o.timeStyle,styles);
        const fields=f.weekday || f.year || f.month || f.day || f.dayPeriod || f.hour || f.minute || f.second || f.fractionalSecondDigits;
        if(ds || ts) {
            if(fields || f.era || f.timeZoneName)throw new Bad("Conflicting date styles and fields");
            if(ds) {
                s.dateStyle=ds;
                f.year=ds==="short"?"2-digit":"numeric";
                f.month=ds==="short"?"numeric":ds==="medium"?"short":"long";
                f.day="numeric";
                if(ds==="full")f.weekday="long";
            }
            if(ts) {
                s.timeStyle=ts;
                f.hour="numeric";
                f.minute="2-digit";
                if(ts!=="short")f.second="2-digit";
                if(ts==="long" || ts==="full")f.timeZoneName=ts==="full"?"long":"short";
            }
        } else if(!fields) f.year=f.month=f.day="numeric";
        if(f.fractionalSecondDigits && (f.hour || f.minute) && !f.second)f.second="2-digit";
        if(f.hour) {
            if(f.second && !f.minute)f.minute="2-digit";
            s.hourCycle=cycle;
            s.hour12=cycle==="h11" || cycle==="h12";
            if(!s.hour12 && !spanish)f.hour="2-digit";
            if(f.minute)f.minute="2-digit";
        }
        if(f.second && f.minute)f.second="2-digit";
        if(!ds && !ts)for(const key in f)if(f[key]!==undefined)s[key]=f[key];
        apply(put,dates,[this,{__proto__:null,settings:s,fields:f,bound:undefined}]);
    }
    function padded(n,form) {
        return form==="2-digit" ? part("0"+string(n),-2) : string(n);
    }
    function label(name,form) {
        return form==="long"?name:part(name,0,form==="short"?3:1);
    }
    function dateTime(rec,value,parts) {
        const d=new Time(value===undefined ? now() : +value);
        const year=apply(yearOf,d,[]);
        if(year!==year)throw new Invalid("Invalid time value");
        const s=rec.settings, f=rec.fields, w=writer(parts), emit=w.emit;
        const literal=v=>emit("literal",v);
        const words=f.month==="long" || f.month==="short" || f.month==="narrow";
        const hasDate=f.weekday || f.month || f.day || f.year || f.era;
        const hasTime=f.hour || f.minute || f.second || f.fractionalSecondDigits || f.dayPeriod;
        const es=s.locale!=="en-US";
        if(f.weekday) {
            const n=apply(weekdayOf,d,[]);
            const weekday=es && f.weekday==="narrow"?"DLMXJVS"[n]:label((es?weekdaysES:weekdays)[n],f.weekday);
            emit("weekday",weekday);
            if(f.month || f.day || f.year)literal(", ");
        }
        const separator=f.month==="long"?" de ":words?" ":"/";
        if(es && f.day) {
            emit("day",padded(apply(dayOf,d,[]),f.day));
            if(f.month)literal(separator);
        }
        if(f.month) {
            const m=apply(monthOf,d,[]);
            let value;
            if(!words)value=padded(m+1,f.month);
            else if(es && f.month==="narrow")value=apply(upper,monthsES[m][0],[]);
            else if(es && f.month==="short" && m===8)value="sept";
            else value=label((es?monthsES:months)[m],f.month);
            emit("month",value);
        }
        if(!es && f.day) {
            if(f.month)literal(words?" ":"/");
            emit("day",padded(apply(dayOf,d,[]),f.day));
        }
        if(f.year) {
            if(f.month || f.day)literal(es?separator:words && f.day?", ":words?" ":"/");
            emit("year",padded(year<1?1-year:year,f.year));
        }
        if(f.era) {
            if(f.weekday || f.month || f.day || f.year)literal(" ");
            const era=year<1?"BC":"AD";
            if(es)emit("era",f.era==="long"?(year<1?"antes de Cristo":"después de Cristo"):year<1?"a. C.":"d. C.");
            else emit("era",f.era==="long"?(year<1?"Before Christ":"Anno Domini"):f.era==="narrow"?era[0]:era);
        }
        if(hasDate && hasTime)literal(!es && f.month==="long"?" at ":", ");
        const h=apply(hourOf,d,[]);
        if(f.hour) {
            const value=s.hourCycle==="h12"?(h%12||12):s.hourCycle==="h11"?h%12:s.hourCycle==="h24"?(h||24):h;
            emit("hour",padded(value,f.hour));
        }
        if(f.minute) {
            if(f.hour)literal(":");
            emit("minute",padded(apply(minuteOf,d,[]),f.minute));
        }
        if(f.second) {
            if(f.minute || f.hour)literal(":");
            emit("second",padded(apply(secondOf,d,[]),f.second));
        }
        if(f.fractionalSecondDigits) {
            if(f.second)literal(es?",":".");
            emit("fractionalSecond",part(part("00"+string(apply(msOf,d,[])),-3),0,f.fractionalSecondDigits));
        }
        if(s.hour12 || (!f.hour && f.dayPeriod)) {
            if(f.hour || f.minute || f.second || f.fractionalSecondDigits)literal(" ");
            const period=h<6 || h>=21?"at night":h<12?"in the morning":h<18?"in the afternoon":"in the evening";
            if(es) {
                const when=h<6?"de la madrugada":h<12?"de la mañana":h<20?"de la tarde":"de la noche";
                emit("dayPeriod",f.dayPeriod?when:h<12?"a. m.":"p. m.");
            } else emit("dayPeriod",f.dayPeriod?period:h<12?"AM":"PM");
        }
        if(f.timeZoneName) {
            literal(hasTime?" ":", ");
            const z=f.timeZoneName;
            emit("timeZoneName",z==="long"?(es?"tiempo universal coordinado":"Coordinated Universal Time"):z==="short"?"UTC":"GMT");
        }
        return w.finish();
    }
    formatter(DateTimeFormat,"DateTimeFormat",dates,dateTime);
    property(globalThis,"Intl",intl);
})
