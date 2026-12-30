# Mi Terminal (versión Rust)

Cliente SSH para Windows, liviano y enfocado en administrar servidores Linux (pensado para
instancias EC2 con Ubuntu). Reúne en una sola ventana lo que normalmente se hace con
MobaXterm, PuTTY y WinSCP.

Es la misma app que la versión en Electron, reescrita con un núcleo en **Rust** sobre
[Tauri](https://tauri.app/). La interfaz y las funciones son las mismas, y usa los mismos
datos: al instalarla encima, las sesiones, huellas, preferencias y el token de los agentes
siguen funcionando sin cambios.

## Funciones

- **Terminal SSH con pestañas.** Colores, `top`, `nano`, `vim`, etc. Copiar al seleccionar,
  pegar con clic derecho o `Ctrl+Shift+V`. Enter en una pestaña desconectada la reconecta.
- **Consolas locales.** El botón **+ Consola** abre PowerShell, CMD, Git Bash o una
  distribución de WSL (por ejemplo Ubuntu) de este equipo en una pestaña más. Solo se
  ofrecen las que están instaladas.
- **Agentes de IA (MCP).** Claude Code, Cursor, Codex u otro cliente MCP pueden usar la app:
  abrir sesiones, ejecutar comandos, leer la salida y manejar archivos. Solo en las sesiones
  que marques y con tu aprobación en cada acción. Ver [Agentes de IA](#agentes-de-ia-mcp).
- **Gestor de sesiones.** Agrupadas por carpeta y con búsqueda. Autenticación por contraseña
  (también *keyboard-interactive*), clave privada (OpenSSH o **PuTTY `.ppk` v2 y v3**) o
  agente SSH (Pageant/OpenSSH de Windows).
- **Explorador SFTP.** Navegar, subir (botón o arrastrando archivos), descargar, renombrar,
  crear carpetas y borrar.
  - **Modo sudo:** opera como administrador para escribir en carpetas de `root` o `www-data`.
    Los archivos nuevos quedan con el dueño de su carpeta.
  - **Edición remota (estilo WinSCP):** doble clic abre el archivo en tu editor y cada vez
    que guardas se sube solo al servidor.
- **Túneles SSH** locales y remotos, configurados por sesión.
- **Barra de estadísticas del servidor:** CPU con gráfico, RAM, red, tiempo encendido,
  usuarios conectados y uso de discos, actualizada cada 2 segundos. Ocupa siempre una
  línea: si no cabe todo, se recorre con las flechas o la rueda del mouse.
- **Paneles ajustables:** el ancho de la lista de sesiones y del panel SFTP se cambia
  arrastrando el divisor (doble clic vuelve al original) y se recuerda.

## Tecnologías

| Pieza | Versión | Uso |
|---|---|---|
| [Rust](https://www.rust-lang.org/) | 1.101 estable | Todo el núcleo: sesiones, SSH, SFTP, túneles, cifrado, consolas y servidor MCP. |
| [Tauri](https://tauri.app/) | 2 | App de escritorio. La ventana usa WebView2 (el motor de Edge que ya trae Windows), así que no incluye un navegador propio. |
| [russh](https://github.com/Eugeny/russh) + [russh-sftp](https://github.com/AspectUnk/russh-sftp) | 0.67 / 4 | Conexión SSH, autenticación, terminal, SFTP, túneles y canal de estadísticas. Rust puro, sin depender de OpenSSH ni PuTTY. Criptografía con `ring`. |
| [ssh-key](https://github.com/RustCrypto/SSH) | (vía russh) | Lee claves OpenSSH y PuTTY `.ppk` v2/v3 (con Argon2). |
| [portable-pty](https://github.com/wezterm/wezterm/tree/main/pty) | 0.9 | Consolas locales mediante ConPTY de Windows (de WezTerm). |
| [axum](https://github.com/tokio-rs/axum) + [tokio](https://tokio.rs/) | 0.8 / 1 | Servidor MCP local y todo el trabajo en segundo plano. |
| [xterm.js](https://xtermjs.org/) | 6 | El terminal en pantalla (el mismo de VS Code), con los complementos `fit` y `webgl`. |
| HTML, CSS y JavaScript | — | Interfaz sin frameworks (la misma de la versión Electron). |
| Tauri bundler + NSIS | 2 | Genera el instalador `.exe` para Windows. |

Avisos nativos de Windows (*TaskDialog*), cifrado DPAPI y apertura de archivos usan la API
de Windows directamente (crate `windows`).

## Estructura

```
src-tauri/
  src/
    lib.rs             Arranque, ventana, comandos que usa la interfaz y ajustes MCP
    store.rs           Sesiones, preferencias y carpeta de datos (%APPDATA%\mi-terminal)
    crypto.rs          Cifrado de secretos (DPAPI + AES-256-GCM, compatible con la versión Electron)
    ssh.rs             Conexión SSH, autenticación, huellas de servidores y túneles
    sftp.rs            SFTP, modo sudo y edición remota
    stats.rs           Estadísticas del servidor (lee /proc, df y who por un canal SSH aparte)
    local.rs           Consolas locales: detecta las instaladas y las abre con ConPTY
    mcp.rs             Servidor MCP local (HTTP en 127.0.0.1, con token)
    agent.rs           Herramientas que usan los agentes y aprobación de cada acción
    dialogs.rs         Avisos nativos de Windows
  capabilities/        Permisos de la ventana (solo eventos; nada más del sistema)
  tauri.conf.json      Configuración de la app y del instalador
  icons/               Iconos
ui/
  index.html           Estructura de la ventana
  bridge.js            Puente entre la interfaz y el núcleo en Rust (lo único que la interfaz puede usar)
  renderer.js          Interfaz: pestañas, árbol de sesiones, panel SFTP, barra de estadísticas
  styles.css           Estilos (tema oscuro)
  vendor/              xterm.js y sus complementos
```

## Desarrollo

Requiere:

- [Rust](https://rustup.rs/) (estable).
- **Visual Studio Build Tools** con *Desarrollo para el escritorio con C++*.
- [Node.js](https://nodejs.org/) 20 o superior (solo para la herramienta de Tauri).

```bash
npm install
npm run dev
```

La primera compilación tarda varios minutos; las siguientes son rápidas.

## Generar el instalador

```bash
npm run dist
```

Crea `src-tauri\target\release\bundle\nsis\Mi Terminal_<versión>_x64-setup.exe`. Instala
solo para el usuario actual (sin permisos de administrador) y crea accesos directos en el
menú Inicio. Para una versión nueva, sube `version` en `src-tauri\tauri.conf.json` y
`src-tauri\Cargo.toml`, vuelve a generar e instala encima: las sesiones se conservan.

El instalador no tiene firma digital, así que Windows mostrará "Windows protegió su PC".
Hay que pulsar **Más información → Ejecutar de todas formas**.

**Pasar desde la versión Electron:** cierra la versión anterior antes de abrir esta. Las dos
usan la misma carpeta de datos y el mismo puerto MCP, así que no deben estar abiertas a la
vez. Puedes desinstalar la anterior desde *Configuración → Aplicaciones*; la carpeta de
datos no se borra.

## Agentes de IA (MCP)

Mi Terminal puede actuar como servidor [MCP](https://modelcontextprotocol.io/) para que un
agente de IA trabaje en tus servidores a través de la app. Viene **apagado**.

**Activarlo**

1. Botón **MCP** (arriba de la lista de sesiones) → *Activar acceso de agentes*.
2. Edita cada sesión que quieras compartir y marca **Permitir agentes (MCP)**. Las demás
   son invisibles para el agente.
3. En el mismo panel, pulsa el botón de tu agente: copia la configuración lista para pegar.
   - **Claude Code:** pégala en una terminal.
   - **Cursor:** pégala en `.cursor\mcp.json` de tu carpeta de usuario.
   - **Codex:** pégala al final de `.codex\config.toml` de tu carpeta de usuario.

La app debe estar abierta para que el agente pueda conectarse. Si venías de la versión
Electron, la configuración que ya tenías en tus agentes sigue sirviendo.

**Qué puede hacer un agente**

| Herramienta | Qué hace | Aprobación |
|---|---|---|
| `list_sessions`, `list_consoles`, `list_tabs` | Ver sesiones habilitadas, consolas locales y pestañas abiertas. | No |
| `open_session`, `open_console` | Abrir una pestaña SSH o una consola local. | Siempre |
| `create_session` | Crear una sesión guardada (sin contraseñas). | Siempre |
| `read_tab` | Leer lo que se ve en una pestaña. | Una vez por pestaña |
| `run_command`, `send_keys` | Ejecutar un comando o enviar teclas. | Cada vez |
| `sftp_list`, `sftp_read`, `sftp_write`, `sftp_upload`, `sftp_download` | Listar, leer, escribir, subir y descargar archivos. | Cada vez |

Cada aprobación muestra el texto exacto (el comando, la ruta, el contenido). En el panel
MCP eliges dónde aparece:

- **En el agente** (por defecto): la pregunta sale dentro de Codex, Claude Code o Cursor,
  donde estás trabajando. Usa el mecanismo *elicitation* de MCP. Si el agente no sabe
  mostrarla, se usa el aviso de Mi Terminal; nunca se aprueba sola.
- **En Mi Terminal** (más seguro): un aviso de la app, con **Rechazar** como botón por
  defecto. Nada se ejecuta sin tu clic en la app, aunque alguien obtenga el token.

Sin respuesta en 2 minutos, la solicitud se rechaza. **Permitir todo en esta pestaña**
deja de preguntar para esa pestaña hasta que se cierre o se desconecte; la pestaña muestra
una etiqueta **MCP** y un clic en ella quita el permiso.

Si el agente contesta al instante (en menos de 1,5 segundos), nadie alcanzó a leer la
pregunta: el agente respondió solo. Eso **nunca cuenta como aprobación**, ni siquiera si
la respuesta fue "aceptar", y Mi Terminal muestra su propio aviso. Para dar permiso
completo a una pestaña desde la app: clic derecho sobre la pestaña → **Agentes (MCP):
permitir todo en esta pestaña**. Cada aprobación queda anotada en `agent-log.jsonl`.

**Límites de seguridad**

- El servidor escucha solo en `127.0.0.1` (no es accesible desde la red) y exige un token
  de 256 bits, comparado en tiempo constante. Rechaza peticiones de páginas web (cabecera
  `Origin`) y de nombres de host ajenos.
- El agente nunca recibe contraseñas, frases de paso ni claves, y no puede indicarlas: si
  hacen falta, la app te las pide a ti.
- Las consolas locales quedan fuera salvo que actives *Permitir también consolas locales*.
- Un comando debe caber completo en el aviso (máximo 2000 caracteres) y no puede llevar
  caracteres de control ocultos.
- No descarga a tu PC archivos de tipo ejecutable ni reemplaza archivos existentes.
- Todo queda en `agent-log.jsonl`.

Lo que ve el agente (la salida de los comandos, el contenido de los archivos) se envía al
proveedor de ese agente. Habilita solo las sesiones donde eso sea aceptable, y trata el
token como una contraseña: si se filtra, usa **Generar token nuevo**.

## Dónde se guardan los datos

Fuera del proyecto, en `%APPDATA%\mi-terminal\` (la misma carpeta de la versión Electron):

| Archivo | Contenido |
|---|---|
| `sessions.json` | Sesiones. Las contraseñas y frases de paso van cifradas (AES-256-GCM con una clave protegida por DPAPI de Windows): solo tu usuario, en tu equipo, puede descifrarlas. |
| `Local State` | La clave de cifrado anterior, protegida con DPAPI. |
| `known_hosts.json` | Huellas de los servidores en los que confiaste. Si una cambia, la conexión se bloquea. |
| `settings.json` | Preferencias: editor elegido y acceso de agentes (el token va cifrado). |
| `agent-log.jsonl` | Registro de cada acción pedida por un agente: fecha, herramienta, datos y resultado. |

Las copias temporales de la edición remota se guardan en `%TEMP%\mi-terminal-edit\` y se
borran al cerrar la pestaña o la app.

## Seguridad

- **Núcleo en Rust:** el código que habla con la red y maneja secretos no tiene errores de
  memoria del tipo desbordamiento de búfer o uso después de liberar.
- **Ventana aislada:** la interfaz solo puede llamar a los comandos de la app (no tiene
  acceso a archivos, procesos ni red), con política de contenido estricta. No puede navegar
  a otras páginas ni abrir ventanas nuevas.
- **Los secretos nunca llegan a la interfaz:** contraseñas y frases de paso se descifran
  solo en el núcleo, al conectar.
- **Verificación de servidores:** la primera conexión muestra la huella SHA-256. Las
  siguientes se comparan y, si cambia, la conexión se detiene. Si sabes que el servidor se
  reinstaló, el mismo aviso permite aceptar la huella nueva (con doble confirmación), o
  puedes usar **Olvidar huella del servidor** en el menú de la sesión.
- **Algoritmos modernos:** se excluyen los basados en SHA-1.
- **Archivos del servidor:** los nombres y datos que llegan del servidor se muestran como
  texto, nunca como HTML. Con el programa predeterminado de Windows no se abren tipos
  ejecutables (`.bat`, `.exe`, `.js`, `.lnk`…), para que un servidor comprometido no
  pueda ejecutar nada en tu PC.
- **Ejecutable reforzado:** la versión instalada no trae herramientas de desarrollo, no
  acepta depuración remota y no tiene los modos de prueba (solo existen al compilar en
  desarrollo).
- **Consolas locales acotadas:** la interfaz solo puede elegir una consola de la lista que
  arma el núcleo (PowerShell, CMD, Git Bash, WSL); no puede pedir que se ejecute un
  programa o comando cualquiera.
- **Agentes con permiso explícito:** el acceso por MCP viene apagado, solo alcanza a las
  sesiones marcadas y cada acción se aprueba (ver [Agentes de IA](#agentes-de-ia-mcp)).
- **Túneles solo locales:** escuchan en `127.0.0.1`, no en la red.

Precauciones de uso:

- El **modo sudo** da control total del servidor. Actívalo solo donde lo necesites.
- Si un programa malicioso corre con tu usuario de Windows, puede descifrar las
  contraseñas guardadas, igual que con cualquier otro cliente SSH. Si prefieres no
  guardarlas, deja el campo vacío y la app las pedirá al conectar.
- No hay actualizaciones automáticas: mantén la app al día generando versiones nuevas
  (`cargo update` y `npm update`, luego prueba y vuelve a generar el instalador).
- **Nunca** pongas claves ni archivos de sesiones dentro de esta carpeta. El `.gitignore`
  los excluye, pero lo más seguro es tenerlos fuera.
