*** Settings ***
Resource    openai.resource

*** Test Cases ***
A synthesized OpenAI event rejects an extra field
    ${server}=    Event Adapter    RealtimeServerEvent
    &{done}=    Create Dictionary    type=response.output_audio.done    event_id=e1
    ...    response_id=r1    item_id=i1    output_index=${0}    content_index=${0}
    Validate OpenAI Event    ${server}    ${done}
    Set To Dictionary    ${done}    undeclared=extra
    Run Keyword And Expect Error    *extra_forbidden*    Validate OpenAI Event    ${server}    ${done}

A synthesized OpenAI client event rejects a nested extra field
    ${client}=    Event Adapter    RealtimeClientEvent
    &{session}=    Create Dictionary    type=realtime
    &{update}=    Create Dictionary    type=session.update    session=${session}
    Validate OpenAI Event    ${client}    ${update}
    Set To Dictionary    ${session}    undeclared=extra
    Run Keyword And Expect Error    *extra_forbidden*    Validate OpenAI Event    ${client}    ${update}
