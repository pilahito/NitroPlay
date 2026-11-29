# NitroPlay - Estado

Fuente de verdad: `rust/PLAN.md` (especificación vigente, sección "Especificación vigente") y `CLAUDE.md`.

## Rama activa
- `rust-paso0-titan`: Paso 0, Paso 1 (catálogo de 40 temas, 35 marcos PNG con recorte transparente, Steam/Wallhaven HD y actualizador Novedades) y Paso 2 (`session.rs`) verificados en TITAN (`cargo test --workspace --exclude nitroplay-ref-sys`: 56 tests `nitroplay-core` + 11 `psn-account` en verde).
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

## Paso 2 - Sesión de juego remoto NitroPlay en Rust puro (`nitroplay-core::session` + `nitroplay-gui`) - [hecho en código, pendiente prueba PS5 real]
- Trait `ConsoleBackend` (`ConsoleFamily`) y `PlayStationBackend` nativo en Rust puro (`NitroPlayProtocol`, `NitroPlaySession`, `NitroPlayStream`).
- Negociación HTTP de sesión (`GET /sie/ps5/rp/sess/init`, `/sie/ps4/rp/sess/init`, `/sce/rp/session` en puerto `9295`) con `RP-Registkey`, `RP-Nonce` (base64 -> 16 bytes), `RP-Application-Reason` y reintento automático por `RP-Version` mismatch.
- Derivación de claves `RpCrypt::init_auth` y canal de control cifrado `Ctrl` (cabeceras cifradas `RP-Auth`, `RP-Did`, `RP-OSType`, `RP-StartBitrate`, `RP-StreamingType`; tramas binarias cifradas `SESSION_ID`, `HEARTBEAT_REQ`/`REP`, `LOGIN_PIN_REQ`/`REP`, `ENABLE_DUALSENSE_FEATURES`, `GO_HOME`, `GOTO_BED`, `MIC_TOGGLE`).
- Base multimedia `NitroPlayStream` + `TakionPacketType` + detección de keyframes IDR H.264/H.265.
- Tests unitarios locales en `session.rs` simulando handshake, heartbeat, PIN de inicio de sesión y version mismatch por TCP localhost.
- Conectado en `nitroplay-gui` (pestaña **Consola**): botón **Conectar (Sesión)** en consolas vinculadas, panel de estado en vivo, entrada de PIN de consola si se solicita, **Botón PS (Inicio)**, **Reposo consola** y **Desconectar**.

## Pendiente (próxima ronda)
- Probar el handshake real de `NitroPlaySession` contra la PS5 `192.168.8.44` en la red local.
- Generar los 5 marcos restantes de Multiplataforma (*Baldur's Gate 3*, *GTA V*, *Sekiro*, *Persona 5 Royal*, *Monster Hunter World*) cuando se restablezca la cuota de generación de imágenes.
- Completar recepción UDP Takion/Senkusha (puerto `9296`) con flujo real de frames hacia el decodificador.
- Paso 3: renderizador `wgpu` DX12 + HDR10 + decodificación hardware + composición de marcos PNG + mando DualSense + jugar fuera de casa.
- Paso 4: `nitroplay-ffi`, Android y Meta Quest VR.

## Decisiones abiertas
- `rpcrypt_tables.rs`: se mantiene (opción a). Son claves del protocolo de Sony generadas desde `lib/src/rpcrypt.c` de chiaki-ng, que ya es público en el repo. La atribución AGPL de `lib.rs` se conserva.
- `Claude outputs/` excluido del repositorio (parche duplicado).
