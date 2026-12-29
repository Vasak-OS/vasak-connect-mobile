/**
 * El reconocedor de gestos del touchpad: convierte punteros táctiles en los
 * eventos de puntero del contrato `InputEvent` (`vasak-connect-protocol`).
 *
 * - un dedo que se mueve → `pointer_motion` relativo;
 * - tap con un dedo → clic izquierdo;
 * - dos dedos que se mueven → `pointer_scroll` en pasos de rueda;
 * - tap con dos dedos → clic derecho.
 *
 * Es lógica pura, sin DOM ni Tauri: recibe las coordenadas de cada puntero y
 * entrega eventos por una función. Los movimientos se **agrupan**: se acumulan y
 * se emiten como mucho cada `FLUSH_MS`, no uno por evento táctil, y lo que no se
 * pudo emitir por redondeo (la fracción) queda para el próximo envío.
 */

export type PointerButtonName = 'left' | 'right' | 'middle';

/** Igual que `PointerInput` del lado de Rust (`etiqueta = "event"`, snake_case). */
export type PointerInput =
	| { event: 'pointer_motion'; dx: number; dy: number }
	| { event: 'pointer_button'; button: PointerButtonName; pressed: boolean }
	| { event: 'pointer_scroll'; dx: number; dy: number };

/** Cada cuántos milisegundos como mucho se emite un movimiento agrupado. */
export const FLUSH_MS = 16;
/** Un toque más largo que esto no es un tap. */
export const TAP_MAX_MS = 250;
/** Lo que se puede mover un dedo (px) y seguir siendo un tap. */
export const TAP_SLOP_PX = 10;
/** Ganancia del puntero: píxeles de la PC por píxel de dedo. */
export const POINTER_GAIN = 1.6;
/** Píxeles de dedo por paso de rueda. */
export const SCROLL_PX_PER_STEP = 24;
/** Desplazamiento «natural»: el contenido sigue a los dedos. */
export const NATURAL_SCROLL = true;

interface Contact {
	x: number;
	y: number;
	/** Lo que lleva recorrido este dedo (px), sumando cada tramo. */
	travel: number;
}

export interface TouchpadOptions {
	/** Se llama con cada evento a mandar al escritorio. */
	emit: (input: PointerInput) => void;
	/** El reloj en ms; inyectable para las pruebas. */
	now?: () => number;
	/** Agenda un vaciado diferido; devuelve cómo cancelarlo. Inyectable. */
	schedule?: (fn: () => void, ms: number) => () => void;
}

function defaultSchedule(fn: () => void, ms: number): () => void {
	const id = setTimeout(fn, ms);
	return () => clearTimeout(id);
}

export class TouchpadGestures {
	private readonly emit: (input: PointerInput) => void;
	private readonly now: () => number;
	private readonly schedule: (fn: () => void, ms: number) => () => void;

	private readonly contacts = new Map<number, Contact>();
	private maxContacts = 0;
	private startedAt = 0;
	private moved = false;
	private travel = 0;

	/** Movimiento acumulado todavía sin emitir (con su fracción). */
	private pendingX = 0;
	private pendingY = 0;
	private mode: 'motion' | 'scroll' = 'motion';
	private cancelFlush: (() => void) | null = null;
	/**
	 * El gesto actual tuvo un contacto cancelado por el sistema: no puede terminar
	 * en clic, ni siquiera si después aterrizan más dedos (`down` vuelve a subir
	 * `maxContacts`). Se limpia recién cuando `down` arranca un gesto sin contactos.
	 */
	private tapCancelled = false;

	constructor(options: TouchpadOptions) {
		this.emit = options.emit;
		this.now = options.now ?? (() => performance.now());
		this.schedule = options.schedule ?? defaultSchedule;
	}

	down(id: number, x: number, y: number): void {
		if (this.contacts.size === 0) {
			this.maxContacts = 0;
			this.startedAt = this.now();
			this.moved = false;
			this.travel = 0;
			this.pendingX = 0;
			this.pendingY = 0;
			this.tapCancelled = false;
		} else {
			// Cambia la cantidad de dedos: lo pendiente era de otro gesto.
			this.flush();
			this.pendingX = 0;
			this.pendingY = 0;
		}
		this.contacts.set(id, { x, y, travel: 0 });
		this.maxContacts = Math.max(this.maxContacts, this.contacts.size);
		this.mode = this.contacts.size >= 2 ? 'scroll' : 'motion';
	}

	move(id: number, x: number, y: number): void {
		const contact = this.contacts.get(id);
		if (!contact) return;
		const ddx = x - contact.x;
		const ddy = y - contact.y;
		contact.x = x;
		contact.y = y;

		// Con dos dedos el gesto es el desplazamiento promedio: cada dedo aporta la mitad.
		const share = this.mode === 'scroll' ? 1 / Math.max(this.contacts.size, 1) : 1;
		// El recorrido es el del dedo que más se movió, no la suma de todos: con dos
		// dedos quietos que tiemblan un poco, la suma pasaría el umbral y el tap de
		// dos dedos (clic derecho) se tomaría por movimiento.
		contact.travel += Math.hypot(ddx, ddy);
		this.travel = Math.max(this.travel, contact.travel);
		if (this.travel > TAP_SLOP_PX) this.moved = true;
		if (this.mode === 'motion' && this.contacts.size !== 1) return;
		this.pendingX += ddx * share;
		this.pendingY += ddy * share;
		// El temblor de un tap no mueve el cursor: se retiene hasta cruzar el umbral y
		// entonces se suelta entero (ver `flush`).
		if (this.mode === 'motion' && !this.moved) return;
		this.requestFlush();
	}

	up(id: number): void {
		if (!this.contacts.delete(id)) return;
		if (this.contacts.size > 0) {
			// Quedó al menos otro dedo: se corta lo pendiente para no arrastrar un
			// salto, y el modo se recalcula como en `down` —dos o más dedos siguen
			// en scroll; con uno solo pasa a movimiento—, no se fuerza a movimiento.
			this.flush();
			this.pendingX = 0;
			this.pendingY = 0;
			this.mode = this.contacts.size >= 2 ? 'scroll' : 'motion';
			return;
		}
		this.flush();
		const isTap = !this.moved && !this.tapCancelled && this.now() - this.startedAt <= TAP_MAX_MS;
		if (isTap && this.maxContacts === 1) this.click('left');
		else if (isTap && this.maxContacts === 2) this.click('right');
		this.maxContacts = 0;
	}

	/** El sistema canceló el gesto (p. ej. una notificación): se descarta sin clic. */
	cancel(): void {
		this.cancelFlush?.();
		this.cancelFlush = null;
		this.contacts.clear();
		this.pendingX = 0;
		this.pendingY = 0;
		this.maxContacts = 0;
	}

	/**
	 * El sistema canceló **un** contacto: `pointercancel` llega por dedo, así que se
	 * descarta sólo ese sin emitir clic y los demás siguen intactos. Con dedos
	 * restantes se corta lo pendiente y se recalcula el modo, igual que al levantar
	 * un dedo (`up`); si era el último contacto se descarta el gesto como en `cancel`.
	 * No se llama `up(id)` para el dedo cancelado: podría emitir un tap que el sistema
	 * ya invalidó. El gesto queda marcado (`tapCancelled`) para que tampoco termine en
	 * clic al levantar los dedos que queden, hasta que `down` arranque uno nuevo.
	 */
	cancelPointer(id: number): void {
		if (!this.contacts.delete(id)) return;
		// Envenena el tap del gesto entero: a diferencia de `up` (el usuario levantó el
		// dedo a propósito y el tap de dos dedos puede completarse), un contacto que el
		// sistema canceló no debe terminar en clic, aunque después aterricen más dedos.
		this.tapCancelled = true;
		if (this.contacts.size > 0) {
			this.flush();
			this.pendingX = 0;
			this.pendingY = 0;
			this.mode = this.contacts.size >= 2 ? 'scroll' : 'motion';
			return;
		}
		this.cancelFlush?.();
		this.cancelFlush = null;
		this.pendingX = 0;
		this.pendingY = 0;
		this.maxContacts = 0;
	}

	private click(button: PointerButtonName): void {
		this.emit({ event: 'pointer_button', button, pressed: true });
		this.emit({ event: 'pointer_button', button, pressed: false });
	}

	private requestFlush(): void {
		if (this.cancelFlush) return;
		this.cancelFlush = this.schedule(() => {
			this.cancelFlush = null;
			this.flush();
		}, FLUSH_MS);
	}

	/** Emite lo acumulado, en enteros, y deja la fracción para el próximo envío. */
	flush(): void {
		this.cancelFlush?.();
		this.cancelFlush = null;
		if (this.mode === 'scroll') {
			const sign = NATURAL_SCROLL ? -1 : 1;
			const stepsX = Math.trunc(this.pendingX / SCROLL_PX_PER_STEP);
			const stepsY = Math.trunc(this.pendingY / SCROLL_PX_PER_STEP);
			if (stepsX === 0 && stepsY === 0) return;
			this.pendingX -= stepsX * SCROLL_PX_PER_STEP;
			this.pendingY -= stepsY * SCROLL_PX_PER_STEP;
			this.emit({
				event: 'pointer_scroll',
				dx: sign * stepsX || 0,
				dy: sign * stepsY || 0,
			});
			return;
		}
		// Todavía puede ser un tap: no se mueve el cursor antes del clic.
		if (!this.moved) return;
		const dx = Math.trunc(this.pendingX * POINTER_GAIN);
		const dy = Math.trunc(this.pendingY * POINTER_GAIN);
		if (dx === 0 && dy === 0) return;
		this.pendingX -= dx / POINTER_GAIN;
		this.pendingY -= dy / POINTER_GAIN;
		this.emit({ event: 'pointer_motion', dx, dy });
	}
}
