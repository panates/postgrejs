/* os in the browser build. A page cannot know the machine's memory, so it
   answers 0, as workerd does, and the buffer ceiling falls back to its own
   cap. power-tasks sizes its concurrency from cpus(). */

export function totalmem(): number {
  return 0;
}

export function cpus(): object[] {
  return [{}];
}

export default { totalmem, cpus };
