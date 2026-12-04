wasmtime::component::bindgen!({
    path: "shell/wit", world: "session",
    imports: { default: async | trappable }, exports: { default: async | store },
});
