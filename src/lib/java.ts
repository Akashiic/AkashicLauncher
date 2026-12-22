/**
 * Runtime Java do launcher: Azul Zulu 21, o único Java que o launcher usa.
 * No app desktop o Rust baixa o pacote oficial da Azul no primeiro uso, confere o
 * SHA-256 fixado em src-tauri/src/game/java.rs e extrai em `runtime/zulu-21`.
 * Estes dados são só para exibição.
 */
export const JAVA_RUNTIME = {
  vendor: 'Azul Zulu',
  name: 'Java 21',
  version: '21.0.13.1',
  arch: '64-bit',
  /** Pasta do runtime relativa à pasta de dados do launcher. */
  dir: 'runtime/zulu-21',
  /** Executável (javaw no Windows: sem janela de console). */
  executable: 'runtime/zulu-21/bin/javaw.exe',
  /** Linha que o JVM imprime ao iniciar (logs do modo navegador). */
  vmBanner: 'OpenJDK 64-Bit Server VM, version 21.0.13.1',
} as const

export const javaLabel = `${JAVA_RUNTIME.vendor} · ${JAVA_RUNTIME.name} (${JAVA_RUNTIME.version})`
