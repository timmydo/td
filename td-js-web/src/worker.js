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
        native("post",codec.encode(value,transfer,x=>x!==scope));
    });
    return wire=>{
        const callback=scope.onmessage;
        if(typeof callback==="function")
            apply(callback,scope,[{type:"message",data:codec.decode(wire),target:scope}]);
    };
})
