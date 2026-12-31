// 432 Hz | Dm9 – Bbmaj9 – Fmaj9 – Cadd9/G | common tone C4
track.beatsPerMinute = 38;
track.tuningPitch = 432;
song.endMode = 'release';
const root = Oscillator({type: 'sine', attack: 2.9, decay: 2, sustain: 0.63, release: 3.6});
const pad = Oscillator({type: 'sine', attack: 3.6, decay: 2.2, sustain: 0.65, release: 5.5});
const bridge = Oscillator({type: 'sine', attack: 4.6, decay: 3, sustain: 0.67, release: 7});

floor(root);
inner(pad);
upper(pad);
air(pad);
common(bridge);

track floor(instrument) {
    track.instrument = instrument;
    // Pass 1
    D3*10@3.25 4
    Bb2*10@3.25 4
    F2*10@3.25 4
    G2*10@3.25 4
    // Pass 2
    D3*10@3.25 4
    Bb2*10@3.25 4
    F2*10@3.25 4
    G2*10@3.25 4
}

track inner(instrument) {
    track.instrument = instrument;
    // Pass 1
    A3*7@3.9 4
    F3*7@3.9 4
    A3*7@3.9 4
    E3*7@3.9 4
    // Pass 2
    A3*7@3.9 4
    F3*7@3.9 4
    A3*7@3.9 4
    E3*7@3.9 4
}

track upper(instrument) {
    track.instrument = instrument;
    // Pass 1
    F4*6@4.1 4
    A4*6@4.1 4
    E4*6@4.1 4
    G4*6@4.1 4
    // Pass 2
    F4*6@4.1 4
    A4*6@4.1 4
    E4*6@4.1 4
    G4*6@4.1 4
}

track air(instrument) {
    track.instrument = instrument;
    // Pass 1
    E5*4@4 4
    D5*4@4 4
    G5*4@4 4
    D5*4@4 4
    // Pass 2
    E5*4@4 4
    D5*4@4 4
    G5*4@4 4
    D5*4@4 4
}

track common(instrument) {
    track.instrument = instrument;
    C4*11@32 32
}
