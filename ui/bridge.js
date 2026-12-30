// Puente entre la interfaz y el proceso principal (Rust). Es lo único que la interfaz puede usar:
// la misma API "window.api" de la versión anterior, ahora sobre los comandos de Tauri.
(() => {
  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;

  // Los eventos llegan como [arg1, arg2, …], igual que antes.
  const on = (channel) => (cb) => {
    listen(channel, (e) => cb(...(Array.isArray(e.payload) ? e.payload : [e.payload])));
  };
  // Para lo que antes era "enviar sin esperar respuesta" (teclas, tamaño, cerrar).
  const fire = (cmd, args) => {
    invoke(cmd, args).catch(() => {});
  };

  const api = {
    listSessions: () => invoke('sessions_list'),
    saveSession: (s) => invoke('sessions_save', { input: s }),
    deleteSession: (id) => invoke('sessions_delete', { id }),
    pickKey: () => invoke('pick_key'),
    forgetHostKey: (sessionId) => invoke('hosts_forget', { sessionId }),

    connect: ({ connId, sessionId, password, cols, rows }) =>
      invoke('ssh_connect', { connId, sessionId, password: password ?? null, cols, rows }),
    write: (id, data) => fire('ssh_write', { id, data: String(data) }),
    resize: (id, cols, rows) => fire('ssh_resize', { id, cols, rows }),
    disconnect: (id) => fire('ssh_disconnect', { id }),
    onData: on('ssh:data'),
    onStatus: on('ssh:status'),
    onClosed: on('ssh:closed'),
    onProgress: on('sftp:progress'),
    onStats: on('ssh:stats'),

    local: {
      shells: () => invoke('local_shells'),
      open: ({ connId, shellId, cols, rows }) => invoke('local_open', { connId, shellId, cols, rows }),
    },

    sftp: {
      home: (id) => invoke('sftp_home', { id }),
      list: (id, dir) => invoke('sftp_list', { id, dir }),
      download: (id, p) => invoke('sftp_download', { id, remote: p }),
      upload: (id, dir) => invoke('sftp_upload', { id, dir }),
      // Sube los archivos que el usuario soltó en la ventana: la ventana se los informó
      // directamente al proceso principal; la interfaz no puede indicar rutas.
      uploadDropped: (id, dir) => invoke('sftp_upload_dropped', { id, dir }),
      mkdir: (id, p) => invoke('sftp_mkdir', { id, path: p }),
      remove: (id, p, isDir) => invoke('sftp_remove', { id, path: p, isDir: !!isDir }),
      rename: (id, from, to) => invoke('sftp_rename', { id, from, to }),
      setSudo: (id, on) => invoke('sftp_set_sudo', { id, on: !!on }),
      edit: (id, p) => invoke('sftp_edit', { id, remote: p }),
    },
    onEdited: on('sftp:edited'),
    onFileDrag: on('file:drag'),
    onFileDrop: on('file:drop'),
    onFileLeave: on('file:leave'),

    editor: {
      get: () => invoke('editor_get'),
      choose: () => invoke('editor_choose'),
      useSystem: () => invoke('editor_use_system'),
    },

    // Acceso de agentes por MCP. El token nunca pasa por la interfaz: "copy" lo pone en el portapapeles.
    mcp: {
      get: () => invoke('mcp_get'),
      set: (change) => invoke('mcp_set', { change }),
      newToken: () => invoke('mcp_new_token'),
      copy: (kind) => invoke('mcp_copy', { kind }),
    },
    agent: {
      onRequest: on('agent:req'),
      respond: (reqId, res) => fire('agent_respond', { reqId, res: res ?? null }),
      onPerm: on('agent:perm'),
      revoke: (id) => fire('agent_revoke', { id: String(id) }),
      grant: (id) => invoke('agent_grant', { id: String(id) }),
    },
    onSessionsChanged: on('sessions:changed'),

    clipboard: {
      read: () => invoke('clipboard_read'),
      write: (text) => invoke('clipboard_write', { text: String(text) }),
    },
  };

  Object.defineProperty(window, 'api', { value: Object.freeze(api), writable: false, configurable: false });
})();
