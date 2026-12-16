((native,codec)=>{
    "use strict";
    const apply=Reflect.apply, Bad=TypeError;
    function field(object,k,value) {
        Object.defineProperty(object,k,{__proto__:null,value,enumerable:true,configurable:true,writable:true});
    }
    const scope=globalThis;
    field(scope,"self",scope);
    field(scope,"onmessage",null);
    field(scope,"close",()=>native("close"));
    field(scope,"postMessage",function(value,transfer=undefined) {
        if(!arguments.length) throw new Bad("Expected a message");
        codec.post(value,transfer,x=>x!==scope,wire=>native("post",wire));
    });
    return wire=>{
        const callback=scope.onmessage;
        if(typeof callback==="function")
            apply(callback,scope,[{type:"message",data:codec.decode(wire,true),target:scope}]);
    };
})
