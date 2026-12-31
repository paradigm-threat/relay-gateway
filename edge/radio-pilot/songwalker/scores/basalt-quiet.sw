// Basalt Quiet. Original SongWalker sleep study.
track.beatsPerMinute = 48;
track.tuningPitch = 432;
song.endMode = 'release';

const floorVoice = Oscillator({type: 'sine', attack: 7, decay: 5, sustain: 0.70, release: 10});
const bodyVoice = Oscillator({type: 'sine', attack: 9, decay: 5, sustain: 0.70, release: 11});
const stillVoice = Oscillator({type: 'sine', attack: 16, decay: 5, sustain: 0.70, release: 16});
floor(floorVoice);
body(bodyVoice);
still(stillVoice);

track floor(instrument) {
    track.instrument = instrument;
    D2*12@14 12
    Bb1*12@14 12
    F2*12@14 12
    C2*12@14 12
    D2*12@14 12
    F2*12@14 12
    Bb1*12@14 12
    C2*12@14 12
}

track body(instrument) {
    track.instrument = instrument;
    A3*5@13 12
    F3*5@13 12
    C4*5@13 12
    G3*5@13 12
    A3*5@13 12
    C4*5@13 12
    F3*5@13 12
    G3*5@13 12
}

track still(instrument) {
    track.instrument = instrument;
    D4*5@96 96
}
