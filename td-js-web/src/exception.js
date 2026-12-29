// Web IDL DOMException, in a page or dedicated worker before any author code.
(()=>{
    "use strict";
    const states=new WeakMap(), get=WeakMap.prototype.get, set=WeakMap.prototype.set;
    const apply=Reflect.apply, define=Object.defineProperty, text=String, Bad=TypeError;
    const Base=Error, readProto=Object.getPrototypeOf, setProto=Object.setPrototypeOf;
    const codes=Object.create(null);
    function field(value) {
        if(typeof value==="symbol")throw new Bad("Expected a string");
        return text(value);
    }
    function state(value){
        const s=apply(get,states,[value]);
        if(!s)throw new Bad("Illegal invocation");
        return s;
    }
    class DOMException {
        constructor(message="",name="Error"){
            message=field(message);
            name=field(name);
            // Keep Error's brand and the prototype selected by new.target.
            const error=setProto(new Base(),readProto(this));
            apply(set,states,[error,{__proto__:null,message,name,code:codes[name]??0}]);
            return error;
        }
        get name(){return state(this).name;}
        get message(){return state(this).message;}
        get code(){return state(this).code;}
    }
    const proto=DOMException.prototype;
    Object.setPrototypeOf(proto,Error.prototype);
    for(const key of ["name","message","code"])
        define(proto,key,{__proto__:null,enumerable:true});
    define(proto,Symbol.toStringTag,{__proto__:null,value:"DOMException",configurable:true});
    // Historical constants at 2, 6 and 16 have no corresponding name.
    let value=0;
    for(const [key,name] of [
        ["INDEX_SIZE","IndexSize"],["DOMSTRING_SIZE"],
        ["HIERARCHY_REQUEST","HierarchyRequest"],["WRONG_DOCUMENT","WrongDocument"],
        ["INVALID_CHARACTER","InvalidCharacter"],["NO_DATA_ALLOWED"],
        ["NO_MODIFICATION_ALLOWED","NoModificationAllowed"],["NOT_FOUND","NotFound"],
        ["NOT_SUPPORTED","NotSupported"],["INUSE_ATTRIBUTE","InUseAttribute"],
        ["INVALID_STATE","InvalidState"],["SYNTAX","Syntax"],
        ["INVALID_MODIFICATION","InvalidModification"],["NAMESPACE","Namespace"],
        ["INVALID_ACCESS","InvalidAccess"],["VALIDATION"],["TYPE_MISMATCH","TypeMismatch"],
        ["SECURITY","Security"],["NETWORK","Network"],["ABORT","Abort"],
        ["URL_MISMATCH","URLMismatch"],["QUOTA_EXCEEDED","QuotaExceeded"],
        ["TIMEOUT","Timeout"],["INVALID_NODE_TYPE","InvalidNodeType"],["DATA_CLONE","DataClone"]
    ]){
        value++;
        if(name)codes[name+"Error"]=value;
        for(const object of [DOMException,proto])
            define(object,key+"_ERR",{__proto__:null,value,enumerable:true});
    }
    define(globalThis,"DOMException",{__proto__:null,value:DOMException,writable:true,configurable:true});
})
