let resolve: () => void;
export const authRestored = new Promise<void>(done => { resolve = done; });
export const signalAuthRestored = () => resolve();
