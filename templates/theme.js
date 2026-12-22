    (function(){
      var root=document.documentElement;
      document.addEventListener('click',function(e){
        if(!e.target.closest('.theme-toggle'))return;
        var t=root.getAttribute('data-theme')||(matchMedia('(prefers-color-scheme:dark)').matches?'dark':'light');
        t=t==='dark'?'light':'dark';
        root.setAttribute('data-theme',t);
        try{localStorage.setItem('theme',t)}catch(_){}
      });
      // Last: this throws where storage is blocked.
      var t=localStorage.getItem('theme');
      if(t)root.setAttribute('data-theme',t);
    })();