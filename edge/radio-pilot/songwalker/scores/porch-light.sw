// Porch Light. Original SongWalker sleep study.
track.beatsPerMinute = 48;
track.tuningPitch = 432;
song.endMode = 'release';

const floorVoice = Oscillator({type: 'sine', attack: 7, decay: 5, sustain: 0.70, release: 10});
const bodyVoice = Oscillator({type: 'sine', attack: 9, decay: 5, sustain: 0.70, release: 11});
const stillVoice = Oscillator({type: 'sine', attack: 16, decay: 5, sustain: 0.70, release: 16});
const phraseVoice = Oscillator({type: 'sine', attack: 4.5, decay: 5, sustain: 0.70, release: 9});
floor(floorVoice);
body(bodyVoice);
still(stillVoice);
phrase(phraseVoice);

track floor(instrument) {
    track.instrument = instrument;
    A2*12@14 12
    F2*12@14 12
    C2*12@14 12
    G2*12@14 12
    A2*12@14 12
    C2*12@14 12
    F2*12@14 12
    G2*12@14 12
}

track body(instrument) {
    track.instrument = instrument;
    E4*5@13 12
    A4*5@13 12
    G4*5@13 12
    D4*5@13 12
    E4*5@13 12
    G4*5@13 12
    A4*5@13 12
    D4*5@13 12
}

track still(instrument) {
    track.instrument = instrument;
    A3*5@96 96
}

track phrase(instrument) {
    track.instrument = instrument;
    4
    E4*3@7 8
    A4*2@6 8
    4
    4
    G4*3@7 8
    D4*2@6 8
    4
    4
    A4*3@7 8
    G4*2@6 8
    4
    4
    D4*3@7 8
    E4*2@6 8
    4
}
