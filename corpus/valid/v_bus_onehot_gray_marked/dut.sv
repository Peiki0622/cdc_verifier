module v_bus_onehot_gray_marked (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       rst_n,
    input  logic [1:0] sel_a,
    output logic [3:0] state_b
);
    (* cdc_gray *) logic [3:0] oh_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) oh_q <= 4'b0001;
        else        oh_q <= 4'b0001 << sel_a;
    end

    logic [3:0] sync1, sync2;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) begin sync1 <= 4'b0001; sync2 <= 4'b0001; end
        else        begin sync1 <= oh_q;    sync2 <= sync1;   end
    end
    assign state_b = sync2;
endmodule
