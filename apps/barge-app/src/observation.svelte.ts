import { describeError } from "./format";

export function observation<T>(load: (previous: T | null) => Promise<T>) {
  let data = $state.raw<T | null>(null);
  let at = $state<number | null>(null);
  let error = $state<string | null>(null);
  let reading = $state(true);
  let request = 0;

  return {
    get data() {
      return data;
    },
    get at() {
      return at;
    },
    get error() {
      return error;
    },
    get reading() {
      return reading;
    },
    async read() {
      const current = ++request;
      reading = true;
      try {
        const next = await load(data);
        if (current === request) {
          data = next;
          at = Date.now();
          error = null;
        }
      } catch (error_) {
        if (current === request) {
          error = describeError(error_);
        }
      } finally {
        if (current === request) {
          reading = false;
        }
      }
    },
  };
}
