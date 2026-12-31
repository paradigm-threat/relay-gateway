// Original Sleep study, A4 = 432 Hz.
track.beatsPerMinute = 60;
track.tuningPitch = 432;
song.endMode = 'release';
const heldVoice = Oscillator({type: 'sine', attack: 13, decay: 5, sustain: 0.74, release: 14});
held(heldVoice);
const nearVoice = Oscillator({type: 'sine', attack: 3.2, decay: 5, sustain: 0.74, release: 12});
near(nearVoice);
const farVoice = Oscillator({type: 'sine', attack: 8, decay: 5, sustain: 0.74, release: 13});
far(farVoice);

track held(voice) {
    track.instrument = voice;
    D3*9@102 102
}

track near(voice) {
    track.instrument = voice;
    11
    A4*3.58@5 29
    F4*2.79@5 41
    E4*2.39@5 21
}

track far(voice) {
    track.instrument = voice;
    22
    E4*1.99@6 36
    G4*1.99@6 44
}
