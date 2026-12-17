// Only the Rust dispatcher owns permission decisions. The VM gets fresh wrappers.
export default (catalog, describe, dispatch, schedule, clear) => {
    let entries;
    globalThis.searchTools = (query = '') => {
        const words = String(query).toLowerCase().trim().split(/\s+/);
        return (entries ??= describe()).filter(({name,description}) =>
            words.every(w => (name + ' ' + description).toLowerCase().includes(w)))
            .map(({name, description, readOnly}) => ({name, description, readOnly}));
    };
    globalThis.describeNamespace = name => searchTools().filter(t => t.name.startsWith(name + '.'));
    globalThis.describeTool = name => {
        const spec = (entries ??= describe()).find(e => e.name === (name.includes('.') ? name : 'tool.' + name));
        if (!spec) throw new Error('unknown tool: ' + name);
        return spec;
    };
    for (const [ns,group] of Object.entries(catalog)) {
        const methods = Object.create(null);
        for (const method of group) {
            const key = ns === 'tool' ? method : ns + '.' + method;
            methods[method] = (args={}) => dispatch(key, args);
        }
        globalThis[ns] = methods;
    }
    globalThis.mcp = new Proxy(mcp, {
        get(methods,server) {
            if (typeof server !== 'string' || server === 'then') return undefined;
            if (server in methods) return methods[server];
            return new Proxy(Object.create(null), {
                get(_,tool) {
                    if (typeof tool !== 'string' || tool === 'then') return undefined;
                    return (args={}) => methods.call({server,tool,arguments:args});
                }
            });
        }
    });
    const bind = (object, methods, names, identity) => {
        for (const name of names) {
            Object.defineProperty(object,name,{value:(args={},second) => {
                if (typeof args === 'string') {
                    const field = {press:'key',type:'text',navigate:'url',evaluate:'expression',click:'ref',axDelta:'previousGeneration'}[name];
                    if (!field) throw new TypeError('expected an options object');
                    args = {...second,[field]:args};
                } else if (name==='click' && typeof args==='number') args={x:args,y:second};
                return methods[name]({...args,...identity});
            }});
        }
        return object;
    };
    const open = browser.open;
    browser.open = async args => {
        const tab = await open(typeof args==='string' ? {url:args} : args);
        return bind(tab,browser,['navigate','snapshot','click','type','evaluate','screenshot','close'],{tab:tab.tab});
    };
    const window = computer.window;
    computer.window = async args => {
        const win = await window(typeof args === 'string' ? {id:args} : args);
        const id = win.id;
        Object.defineProperty(win,'ref',{value:ref=>({press:()=>computer.axPress({id,ref})})});
        return bind(win,computer,['ax','axDelta','screenshot','zoom','observe','click','press','type','axPress'],{id});
    };
    computer.clipboard = {read:()=>computer.clipboardRead(),write:text=>computer.clipboardWrite({text})};
    computer.run = async (fn,{args}={}) => fn({desktop:computer,computer,args});
    const emitImage = image;
    globalThis.image = globalThis.generatedImage = value => emitImage(value?.image_url ? value : {
        image_url:'data:' + value?.mimeType + ';base64,' + (value?.dataBase64 ?? value?.data)
    });
    globalThis.notify = message => text({notification:message});
    globalThis.setTimeout = (fn,ms=0,...args) => {
        if (typeof fn !== 'function' || !Number.isInteger(ms) || ms < 0 || ms > 2500)
            throw new TypeError('setTimeout expects a callback and 0..2500 ms');
        return schedule(()=>fn(...args),ms);
    };
    globalThis.clearTimeout = id => clear(id);
    globalThis.sleep = ms => new Promise(resolve=>setTimeout(resolve,ms));
};