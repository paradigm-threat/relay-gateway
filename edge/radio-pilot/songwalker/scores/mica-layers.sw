// Mica Layers. Original SongWalker sleep study.
track.beatsPerMinute = 48;
track.tuningPitch = 432;
song.endMode = 'release';

const floorVoice = Oscillator({type: 'sine', attack: 7, decay: 5, sustain: 0.70, release: 10});
const bodyVoice = Oscillator({type: 'sine', attack: 9, decay: 5, sustain: 0.70, release: 11});
const stillVoice = Oscillator({type: 'sine', attack: 16, decay: 5, sustain: 0.70, release: 16});
const partial1Voice = Oscillator({type: 'sine', attack: 11, decay: 5, sustain: 0.70, release: 14});
const partial2Voice = Oscillator({type: 'sine', attack: 20, decay: 5, sustain: 0.70, release: 14});
floor(floorVoice);
body(bodyVoice);
still(stillVoice);
partial1(partial1Voice);
partial2(partial2Voice);

track floor(instrument) {
    track.instrument = instrument;
    F2*12@14 12
    Db2*12@14 12
    Ab1*12@14 12
    Eb2*12@14 12
    F2*12@14 12
    Ab1*12@14 12
    Db2*12@14 12
    Eb2*12@14 12
}

track body(instrument) {
    track.instrument = instrument;
    C4*5@13 12
    Ab3*5@13 12
    Eb4*5@13 12
    Bb3*5@13 12
    C4*5@13 12
    Eb4*5@13 12
    Ab3*5@13 12
    Bb3*5@13 12
}

track still(instrument) {
    track.instrument = instrument;
    F4*5@96 96
}

track partial1(instrument) {
    track.instrument = instrument;
    3
    F4*5@15 12
    Db4*4@15 12
    Ab3*4@15 12
    Eb4*5@15 12
    F4*4@15 12
    Ab3*4@15 12
    Db4*5@15 12
}

track partial2(instrument) {
    track.instrument = instrument;
    8
    F5*3@15 12
    Db5*2@15 12
    Ab4*2@15 12
    Eb5*3@15 12
    F5*2@15 12
    Ab4*2@15 12
    Db5*3@15 12
}
