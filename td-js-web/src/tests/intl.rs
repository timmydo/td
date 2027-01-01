use super::*;

#[test]
fn intl_spanish_chart_fields_round_trip_without_swapping_day_and_month() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const fmt=new Intl.DateTimeFormat("es",{timeZone:"UTC",weekday:"narrow",
            day:"numeric",month:"numeric",year:"numeric",hour:"numeric",minute:"numeric",second:"numeric"});
        const d=Date.UTC(2026,11,27,0,3,5);
        const fields=fmt.format(d).split(/(?:, | |\/|:)/g);
        if(fields.length!==7 || fields[0]!=="D" ||
           Date.UTC(+fields[3],fields[2]-1,+fields[1],+fields[4],+fields[5],+fields[6])!==d)throw 1;
        if(fmt.resolvedOptions().locale!=="es" || fmt.resolvedOptions().hourCycle!=="h23")throw 2;
        if(fmt.formatToParts(d).map(p=>p.type+":"+p.value).join("|")!==
           "weekday:D|literal:, |day:27|literal:/|month:12|literal:/|year:2026|literal:, |hour:0|literal::|minute:03|literal::|second:05")throw 3;
        const week=new Intl.DateTimeFormat("es-ES",{weekday:"narrow"});
        let narrow="";
        for(let i=0;i<7;i++)narrow+=week.format(d+86400000*i);
        if(narrow!=="DLMXJVS")throw 4;
        const full=Intl.DateTimeFormat(["fr","ES-es","en"],{dateStyle:"full"});
        if(full.resolvedOptions().locale!=="es-ES" || full.format(d)!=="domingo, 27 de diciembre de 2026")throw 5;
        if(Intl.DateTimeFormat(["en","es"]).format(d)!=="12/27/2026")throw 6;
        if(Intl.DateTimeFormat.supportedLocalesOf(["ES","en","es","es-es"]) + ""!=="es,en,es-ES")throw 7;
        if(Intl.NumberFormat.supportedLocalesOf("es").length)throw 8;
        if(Intl.DateTimeFormat("es",{hour12:true,hour:"numeric",minute:"numeric"}).format(d)!=="12:03 a. m.")throw 9;
        if(Intl.DateTimeFormat("es",{hour:"2-digit",minute:"numeric"}).format(d)!=="00:03")throw 10;
    "#,
    );
}

#[test]
fn intl_chart_dates_are_utc_and_have_bound_formatters() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const d = new Date("2026-12-27T00:03:05.678Z");
        const calendar = new Intl.DateTimeFormat("sv-SE",{timeZone:"UTC"});
        if(calendar.format(d)!=="12/27/2026" || calendar.resolvedOptions().locale!=="en-US")throw 1;
        const fmt=Intl.DateTimeFormat(["en-US"],{month:"short",day:"numeric",year:"numeric",timeZone:"Etc/UTC"});
        const bound=fmt.format;
        if(bound!==fmt.format || bound(d)!=="Dec 27, 2026" || fmt.resolvedOptions().timeZone!=="UTC")throw 2;
        if(fmt.formatToParts(+d).map(x=>x.type+":"+x.value).join("|")!==
          "month:Dec|literal: |day:27|literal:, |year:2026")throw 3;
        const time=new Intl.DateTimeFormat([],{hour:"numeric",minute:"numeric",second:"numeric",fractionalSecondDigits:2,hourCycle:"h23"});
        if(time.format(d)!=="00:03:05.67" || time.resolvedOptions().hour12!==false)throw 4;
        if(new Intl.DateTimeFormat("en",{hour:"numeric",minute:"2-digit"}).format(d)!=="12:03 AM")throw 5;
        if(new Intl.DateTimeFormat("en",{weekday:"long"}).format(d)!=="Sunday")throw 6;
        if(new Intl.DateTimeFormat("en",{dateStyle:"full"}).format(d)!=="Sunday, December 27, 2026")throw 7;
        if(Intl.DateTimeFormat.supportedLocalesOf(["en-us","fr","en-US"])+""!=="en-US")throw 8;
        if(Intl.DateTimeFormat().format(0)!=="1/1/1970")throw 9;
    "#,
    );
}

#[test]
fn intl_decimal_rounding_grouping_compact_percent_and_currency() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const label = Intl.NumberFormat("en-US");
        if(label.format(7428)!=="7,428" || label.format(-0)!=="-0" ||
           label.format(9007199254740993n)!=="9,007,199,254,740,993")throw 1;
        if(label.format(1e21)!=="1,000,000,000,000,000,000,000")throw 2;
        const fmt=new Intl.NumberFormat(undefined,{minimumFractionDigits:2,maximumFractionDigits:2,useGrouping:false});
        const f=fmt.format;
        if(f!==fmt.format||f(1.005)!=="1.01"||f(-0.0004)!=="-0.00"||f(9999.999)!=="10000.00")throw 3;
        if(fmt.resolvedOptions().minimumFractionDigits!==2 || fmt.resolvedOptions().useGrouping!==false)throw 4;
        if(new Intl.NumberFormat("en",{style:"percent",maximumFractionDigits:1}).format(0.0125)!=="1.3%")throw 5;
        if(new Intl.NumberFormat("en",{style:"currency",currency:"usd"}).format(3)!=="$3.00")throw 6;
        if(new Intl.NumberFormat("en",{notation:"compact",maximumFractionDigits:1}).format(12500)!=="12.5K")throw 7;
        if(label.formatToParts(-1234.5).map(x=>x.type).join()!=="minusSign,integer,group,integer,decimal,fraction")throw 8;
        if(label.format(NaN)!=="NaN"||label.format(-Infinity)!=="-∞"||
           label.format(1e-30)!=="0"||label.format(0.0005)!=="0.001")throw 9;
        if(new Intl.NumberFormat("en",{minimumIntegerDigits:3,useGrouping:false}).format(2)!=="002")throw 10;
        if(new Intl.NumberFormat("en",{signDisplay:"exceptZero"}).format(-0)!=="0")throw 11;
        if(Intl.NumberFormat("en",{maximumSignificantDigits:2}).format(1688)!=="1,700")throw 12;
    "#,
    );
}

#[test]
fn intl_compact_currency_uses_compact_precision() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const N=Intl.NumberFormat;
        const usd=N("en",{notation:"compact",style:"currency",currency:"USD"});
        for (const [amount,label] of [[12.34,"$12"],[12540,"$13K"],[1254,"$1.3K"],[999.9,"$1K"],[0,"$0"]]){
            if(usd.format(amount)!==label || usd.formatToParts(amount).map(x=>x.value).join("")!==label)throw 1;
        }
        const opts=usd.resolvedOptions();
        if(opts.minimumFractionDigits!==0 || opts.maximumFractionDigits!==0 ||
            opts.minimumSignificantDigits!==1 || opts.maximumSignificantDigits!==2 ||
            opts.roundingPriority!=="morePrecision")throw 2;
        if(N("en",{notation:"compact"}).format(1254)!=="1.3K")throw 3;
        const fixed=N("en",{style:"currency",currency:"USD",notation:"compact",minimumFractionDigits:1});
        if(fixed.format(1254)!=="$1.254K" || fixed.format(2000)!=="$2.0K")throw 4;
        const sign=N("en",{signDisplay:"always"});
        if(sign.format(NaN)!=="+NaN" || sign.format(Infinity)!=="+∞" || sign.format(-0)!=="-0")throw 5;
        if(N("en",{signDisplay:"exceptZero"}).format(NaN)!=="NaN")throw 6;
    "#,
    );
}

#[test]
fn intl_separates_partial_dates_and_times_and_bounds_locale_inputs() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const fmt=o=>Intl.DateTimeFormat("en",o).format(678);
        if(fmt({era:"short",hour:"numeric"})!=="AD, 12 AM")throw 1;
        if(fmt({hour:"numeric",fractionalSecondDigits:2})!=="12:00:00.67 AM")throw 2;
        if(fmt({fractionalSecondDigits:2,dayPeriod:"short"})!=="67 at night")throw 3;
        const tags=Array(256).fill("en"), tag="en-x"+"-abcdefgh".repeat(27)+"-abcdefg";
        if(tag.length!==255 || Intl.NumberFormat.supportedLocalesOf(tags).length!==1 ||
           Intl.DateTimeFormat.supportedLocalesOf(tag).length!==1)throw 4;
        tags.push("en");
        for(const value of [tags, tag+"h"]){
            try{Intl.NumberFormat(value);throw 5}catch(e){if(!(e instanceof RangeError))throw e}
        }
    "#,
    );
}

#[test]
fn intl_validates_options_limits_and_formatter_receivers() {
    let mut p = page("", false);
    run(
        &mut p,
        r#"
        const D=Intl.DateTimeFormat,N=Intl.NumberFormat, d=D(), n=N();
        function fails(want,op){try{op();throw 1}catch(e){if(!(e instanceof want))throw 2}}
        for(const op of [()=>D("en",{timeZone:"Not/AZone"}),()=>D("en",{month:"wide"}),
           ()=>N("en",{maximumFractionDigits:101}),()=>N("en",{minimumFractionDigits:4,maximumFractionDigits:1}),
           ()=>D("not_a_locale"),()=>d.format(NaN),()=>d.format(8.65e15),()=>N("en",{style:"currency",currency:"x"})])
            fails(RangeError,op);
        for(const op of [()=>N(null),()=>N("en",null),()=>N("en",{style:"currency"}),
           ()=>D("en",{timeStyle:"short",hour:"numeric"}),()=>n.format(Symbol()),()=>d.format(1n),
           ()=>Object.getOwnPropertyDescriptor(D.prototype,"format").get.call(n),
           ()=>N.prototype.formatToParts.call(d,5),()=>D.prototype.resolvedOptions.call({})])
            fails(TypeError,op);
        const custom=N("en",{maximumFractionDigits:1}), state=custom.resolvedOptions();
        state.maximumFractionDigits=9;
        Date.prototype.getUTCFullYear=()=>10;
        String.prototype.slice=()=>{throw 3};
        WeakMap.prototype.get=()=>{throw 4};
        Object.defineProperty=()=>{throw 5};
        Array.prototype.join=()=>{throw 6};
        if(d.format(0)!=="1/1/1970" || custom.format(1.66)!=="1.7" || custom.formatToParts(2.3)[2].value!=="3")throw 7;
    "#,
    );
}
