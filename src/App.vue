<script setup lang="ts">
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { useConfigStore } from '@vasakgroup/plugin-config-manager';
import { useI18n } from '@vasakgroup/tauri-plugin-i18n';
import { ActionButton } from '@vasakgroup/vue-libvasak';
import { nextTick, onMounted, onUnmounted, type Ref, ref } from 'vue';
import { esMovil } from '@/tools/platform';
import { saveTheme } from '@/tools/theme-cache';
import TouchpadView from '@/views/TouchpadView.vue';
import WelcomeScreen from '@/views/WelcomeScreen.vue';

const { t } = useI18n();
/** La pantalla activa: el inicio (pareo) o el touchpad del KVM. */
const view = ref<'home' | 'touchpad'>('home');

let unListenConfig: Ref<UnlistenFn | null> = ref(null);

// La primera lectura de la configuración va después del primer dibujo: en
// `onMounted` sin esperar, el layout se pinta con los valores por omisión y la
// configuración llega encima. Esperando a `nextTick`, la ventana ya está en
// pantalla cuando empieza la lectura, y si falla se avisa con el banner y se
// siguen usando los valores por defecto — una ventana con colores por omisión
// sigue siendo usable; una ventana que no monta no.
const configLoading = ref(true);
const configError = ref(false);

onMounted(async () => {
	// Que el layout se pinte primero, antes de cualquier lectura.
	await nextTick();

	// En móvil no hay `config-manager` (su crate no compila para Android; ver
	// `src-tauri/Cargo.toml`), así que no se intenta leer la configuración: los
	// colores salen del piso del esquema en `main.css` —los de VasakOS por
	// omisión— hasta que el pareo traiga el esquema de la PC. Sin esto, cada
	// arranque en el teléfono mostraría el banner de error de configuración.
	if (esMovil()) {
		configLoading.value = false;
		return;
	}

	const configStore = useConfigStore();

	try {
		// Recordar el tema aplicado para que el próximo arranque no parpadee.
		await configStore.loadConfig().then(() => saveTheme());
		configLoading.value = false;
	} catch (error: any) {
		configLoading.value = false;
		configError.value = true;
		console.error('Error al cargar configuración en App.vue', error);
	}

	// Fuera del `try` de la lectura: aunque esa falle o nunca resuelva, los
	// cambios de configuración de después tienen que poder aplicarse. Antes,
	// un fallo en la primera lectura dejaba la suscripción sin registrar y la
	// app se quedaba con los valores por defecto hasta reiniciar.
	try {
		unListenConfig.value = await listen('config-changed', async () => {
			document.startViewTransition(() => {
				configStore.loadConfig().then(() => saveTheme());
			});
		});
	} catch (error: any) {
		console.error('No se pudo escuchar los cambios de configuración', error);
	}
});

onUnmounted(() => {
	if (unListenConfig.value !== null) {
		unListenConfig.value();
	}
});
</script>

<template>
  <div v-if="configLoading" class="config-status">
    Cargando configuración…
  </div>
  <div v-else-if="configError" class="error-banner">
    Error al cargar configuración. Usando valores por defecto.
  </div>
  <div class="flex min-h-dvh flex-col bg-ui-bg">
    <!-- Las dos vistas siguen montadas (`v-show`, no `v-if`): desmontar el inicio
         soltaría sus escuchas y cortaría el descubrimiento y el pareo en curso. -->
    <WelcomeScreen v-show="view === 'home'" />
    <TouchpadView v-show="view === 'touchpad'" :shown="view === 'touchpad'" />
    <nav
      class="sticky bottom-0 grid grid-cols-2 gap-3 border-t border-ui-line-weak bg-ui-surface/70 p-3 pb-[max(0.75rem,env(safe-area-inset-bottom))]">
      <ActionButton
        :label="t('navigation.home')"
        icon="go-home"
        icon-type="symbol"
        :variant="view === 'home' ? 'primary' : 'ghost'"
        full-width
        @click="view = 'home'" />
      <ActionButton
        :label="t('navigation.touchpad')"
        icon="input-touchpad"
        icon-type="symbol"
        :variant="view === 'touchpad' ? 'primary' : 'ghost'"
        full-width
        @click="view = 'touchpad'" />
    </nav>
  </div>
</template>
