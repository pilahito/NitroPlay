# NitroPlay - Estado

Fuente de verdad: `rust/PLAN.md` (especificación vigente, sección "Especificación vigente") y `CLAUDE.md`.

## Rama activa
- `rust-paso0-titan`: Paso 0, Paso 1, Paso 2 y núcleo de Paso 3 (`Takion` UDP `9296` + decodificador Windows Media Foundation NV12 + renderizador nativo `wgpu` `Backends::DX12` + marcos PNG + XInput/teclado + búsqueda DHCP por `host_id`) verificados en compilación y tests en TITAN (`cargo test --workspace --exclude nitroplay-ref-sys`: 61 `nitroplay-core` + 5 `nitroplay-gui` + 11 `psn-account` = 77 tests en verde).
- `rust-psn-account` en GitHub tiene 3 commits que TITAN no tiene (`b29b18df`, `6237a9bf`, `a7a923fd`). Decisión: `b29b18df` y `a7a923fd` descartados; de `6237a9bf` solo la parte de interfaz/renombrado, aplicada en Bloque 3.

## Paso 0 - [hecho]
- `nitroplay-ref-sys` fuera de `default-members`.
- Test `consola_simulada_en_local` corregido (lee el cuerpo antes de responder).
- Pre-release `v0.1.0-pre.0` apuntando a `4d8850cf`.

## Limpieza de documentación - [hecho]
- `rust/PLAN.md`: secciones anteriores a "Especificación vigente" marcadas como `[HISTÓRICO / OBSOLETO]`.
- `rust/PLAN.md` sección 6: formato real del Mega Pack 24 Temas (verificado en los 24).
- Especificación del actualizador (GitHub Releases + Novedades) en `CLAUDE.md` y `rust/PLAN.md` sección 7.

## Paso 1 - interfaz 2.0, temas reales, fondos, WAKEUP y actualizador

### Importador, empaquetado de fábrica y cargador de marcos (`nitroplay-core::pack` + `nitroplay-gui/build.rs`) - [hecho]
- `build.rs` empaqueta en `OUT_DIR/default-themes.zip` los marcos de `C:\Users\David\Downloads\temas` (6 de `marcos/<id>/` + 11 de raíz = 17), los 18 marcos PNG adicionales en `rust/nitroplay-gui/assets/marcos/` y los fondos descargados en `rust/nitroplay-gui/assets/fondos/`. Si faltan carpetas locales en otra máquina, genera un `.zip` válido sin romper la compilación.
- Al arrancar `nitroplay-gui` (`install_default_themes` con migración `default-pack-v3`), guarda datos y configuración en `<proyecto>\nitroplay-data\` (`config.txt`, `temas/`, `updates/`), los fondos en `rust/nitroplay-gui/assets/fondos/` (con fallback a `%APPDATA%\NitroPlay`) y recorta a transparente (`alpha = 0`) los centros negros de los marcos de raíz con flood-fill.
- Incluye `export_pack_zip_with_fondos` para exportar marcos + fondos a `.zip` compatible de ida y vuelta con `import_zip`.
- Ignora siempre `originales/`, `README.txt` y `catalog.json`, y rechaza `../`.

### Galerías de Temas y Marcos (`nitroplay-gui`) - [hecho]
- **Temas**: catálogo de **40 temas de juegos** organizado con filtros **Todos | PlayStation | Nintendo | Retro | Multiplataforma** (12 PlayStation, 10 Nintendo, 8 Retro, 10 Multiplataforma), estética nítida sin `radial-gradient` ni `blur` (velo `rgba(0,0,0,0.45)`), descarga automática de arte oficial real (Steam Store API -> `library_hero.jpg`/`page_bg_generated_v6b.jpg`/`header.jpg` con fallback a Wallhaven API 16:9 >=1920x1080), botones **Descargar todos los temas HD** y **Exportar pack (.zip)**, opción "+ su marco" para los **35 temas con marco**, y **Fondos personalizados** debajo.
- **Marcos**: cuadrícula visual con miniatura real de los **35 marcos** (`17` base + `18` nuevos) + tarjeta "Sin marco", vista previa superior, `F9`/`F11` e importación de carpeta / `.zip`.

### Proveedores de fondos (`nitroplay-core::wallpapers`) - [hecho]
- `THEME_CATALOG` (40 temas), `download_theme_wallpaper` (Steam Official + Wallhaven JSON fallback con tests `MockHttp`), `AlphaCoders`, `PlayStationOficial`, `GameWallpapers` (solo libres) y `list_local`.
- Lectura de dimensiones reales desde cabeceras PNG, JPEG y WebP (`image_dimensions`) sin decodificar píxeles.
- Filtro de miembros (`Sólo Miembros` / `Members Only`) restringido a `GameWallpapers`.

### Detección y WAKEUP (`nitroplay-core::discovery`) - [hecho]
- `ConsoleState` (`Ready` = `200 Ok`, `Standby` = `620 Server Standby`, `Unknown`) con máquina de transición `transition()`.
- `scan_lan`, `wakeup_packet`, `user_credential_from_regist_key` y `wakeup` / `wakeup_with` con transición real `620 Server Standby` -> `200 Ok` probada contra socket UDP simulado.

### Actualizador desde GitHub y Novedades (`nitroplay-core::updater` + `nitroplay-gui`) - [hecho]
- Núcleo `updater.rs`: parseo de releases, orden SemVer, pre-releases, selección de asset por plataforma, `SHA256SUMS.txt` y script `.cmd` de Windows.
- Conectado en `nitroplay-gui`: pestaña **Novedades**, aviso discreto cuando hay nueva versión, interruptor de pre-releases, barra de progreso real, "Descargar e instalar" y "Actualizar y reiniciar".

## Paso 2 - Sesión de juego remoto NitroPlay y transporte Takion UDP/9296 (`nitroplay-core::session`, `takion*`, `nitroplay-gui`) - [hecho y verificado contra PS5 real]
- Trait `ConsoleBackend` (`ConsoleFamily`) y `PlayStationBackend` nativo en Rust puro (`NitroPlayProtocol`, `NitroPlaySession`, `TakionStreamSession`).
- Negociación HTTP de sesión (`GET /sie/ps5/rp/sess/init`, `/sie/ps4/rp/sess/init`, `/sce/rp/session` en puerto `9295`) con `RP-Registkey`, `RP-Nonce`, `RP-Application-Reason` (incluidos `0x80108b10`/`0x80108b13`) y reintento automático por `RP-Version`.
- Derivación `RpCrypt::init_auth`, canal `Ctrl` cifrado (`SESSION_ID`, `HEARTBEAT_REQ`/`REP`, `LOGIN_PIN_REQ`/`REP`, `ENABLE_DUALSENSE_FEATURES`, `GO_HOME`, `GOTO_BED`, `MIC_TOGGLE`).
- Transporte Takion completo en UDP `9296` (`takion_crypt.rs`, `takion_proto.rs`, `takion.rs`): `INIT`/`INIT_ACK`/`COOKIE`/`COOKIE_ACK`, protobuf puro sin dependencias, `BIG`/`BANG` con ECDH `secp256k1` + `GkCrypt` (`HMAC-SHA256`, `AES-128-CTR`, `AES-128-GMAC` con IV de 16 bytes verificado contra OpenSSL), `FrameAssembler` tolerante a paquetes FEC rezagados (219-227 frames consecutivos a 60 FPS en PS5 real), `FeedbackState`/historial de botones y `ControllerHandle`.
- Resolución por `host_id`/`server_mac` (`find_saved_console`, `scan_lan_with_targets`) para conservar la vinculación aunque cambie la IP de la consola por DHCP.
- Conectado en `nitroplay-gui` (pestañas **Inicio** y **Consola**): auto-escaneo al arrancar, auto-despertar (`WAKEUP`) al conectar si estaba en reposo, **Conectar y ver pantalla**, lanzamiento automático de `TakionStreamSession`, entrada de PIN, controles de ventana/pantalla completa/marco y botones **Botón PS**, **Reposo** y **Desconectar**.

## Paso 3 - Renderizador nativo wgpu DX12, decodificador NV12 y entrada en Windows (`nitroplay-gui`: `video_decoder.rs`, `stream_window.rs`) - [implementado y verificado en NV12 real desde PS5]
- `video_decoder.rs`: `MfVideoDecoder` por Windows Media Foundation (H.264 / H.265 MFT con fallback seguro a H.264 y recorte exacto de relleno de macrobloques `1920x1088 -> 1920x1080` preservando `uv_base`) que extrae planos `NV12` (`Y` + `UV`). Probado contra `PS5-558` en `ps5_en_vivo_decodifica_nv12_real` (`1920x1080` NV12 reales con contenido visible).
- `stream_window.rs`: ventana nativa secundaria en `tao` con `wgpu` configurado exclusivamente en **`Backends::DX12`** (sin OpenGL), shaders WGSL para conversión BT.601 limitada -> lineal/sRGB y filtro opcional de nitidez, composición de marco PNG transparente (`viewport_rect` o recorte automático flood-fill del hueco oscuro central), atajos `F9`/`F11`/`Esc`, teclado mapeado a DualSense e hilo de sondeo **XInput** (~125 Hz).
- Empaquetado `--release` actualizado en Escritorio (`NitroPlay.exe`) con `gui/nitroplay.ico` incrustado y carpeta `WebView2` aislada en `nitroplay-data/webview2`.

## Pendiente (próxima ronda)
- Generar los 5 marcos restantes de Multiplataforma (*Baldur's Gate 3*, *GTA V*, *Sekiro*, *Persona 5 Royal*, *Monster Hunter World*) cuando se restablezca la cuota de generación de imágenes.
- HDR10 `Bt2100Pq` en swapchain DX12, decodificación/reproducción de audio Opus y perfil "Fuera de casa" (PSN Wakeup / STUN / IP manual).
- Paso 4: `nitroplay-ffi`, Android y Meta Quest VR.

## Decisiones abiertas
- `rpcrypt_tables.rs`: se mantiene (opción a). Son claves del protocolo de Sony generadas desde `lib/src/rpcrypt.c` de chiaki-ng, que ya es público en el repo. La atribución AGPL de `lib.rs` se conserva.
- `Claude outputs/` excluido del repositorio (parche duplicado).
