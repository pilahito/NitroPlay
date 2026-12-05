# NitroPlay Android / Meta Quest — recuperación de imagen

## Cambios realizados

- Corrección de un bloqueo en el ciclo de vida de `AMediaCodec`: al quitar una superficie no se vuelve a adquirir el mismo mutex desde `kill_decoder`.
- El hilo de decodificación no bloquea la destrucción al mantener el mutex durante `join`; se usa un tiempo finito al consultar fotogramas de salida.
- El cambio de superficie `AMediaCodec_setOutputSurface` ahora comprueba el resultado y conserva la anterior si falla; registra un error legible.
- El flujo Android de GitHub Actions compila pull requests. Solo se permite publicar una release desde una ejecución manual explícita.

## Cómo probar el fallo de pantalla negra

1. Compilar la APK desde GitHub Actions e instalar en Android, conservando el emparejamiento existente.
2. En PS5 usar inicialmente **H.264, 720p, 60 FPS** en NitroPlay para aislar incompatibilidades H.265.
3. Iniciar una sesión, comprobar imagen y sonido; salir, entrar y bloquear/desbloquear la pantalla varias veces.
4. Si hay audio sin vídeo, activar logs detallados y recopilar solo líneas de `AMediaCodec` y `Video Decoder`, **sin incluir credenciales, PIN ni datos de cuenta**.
5. En Meta Quest lanzar NitroPlay desde aplicaciones desconocidas como aplicación Android 2D y comprobar que el panel se puede redimensionar.

## Limitaciones

- La APK Android comparte la base con Meta Quest, **no es una aplicación OpenXR inmersiva**.
- Esta corrección no demuestra por sí sola el arreglo del problema de pantalla negra en Windows: Windows utiliza otra ruta de renderizado.
- No se ha compilado ni probado el dispositivo desde esta sesión; publicar una release estable requiere que pasen las pruebas y haya verificación de imagen real.
