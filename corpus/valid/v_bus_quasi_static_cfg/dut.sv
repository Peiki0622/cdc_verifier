module v_bus_quasi_static_cfg (
    input  logic        clk_a,
    input  logic        clk_b,
    input  logic        rst_n,
    input  logic        wr_en,
    input  logic [15:0] cfg_in,
    output logic [15:0] cfg_out
);
    (* cdc_static *) logic [15:0] cfg_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n)     cfg_q <= 16'd0;
        else if (wr_en) cfg_q <= cfg_in;
    end

    logic [15:0] dst_q;
    always_ff @(posedge clk_b or negedge rst_n) begin
        if (!rst_n) dst_q <= 16'd0;
        else        dst_q <= cfg_q;
    end
    assign cfg_out = dst_q;
endmodule
